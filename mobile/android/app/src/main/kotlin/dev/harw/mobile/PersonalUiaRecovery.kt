package dev.harw.mobile

import java.io.ByteArrayInputStream
import java.io.DataInputStream
import java.nio.ByteBuffer
import java.util.concurrent.atomic.AtomicLong
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.ConnectionPhase

private const val MaxNativeRecoveryBytes = 8192
private const val MaxCycleReferenceBytes = 8192
internal const val MaxPersonalUiaRecoveryBytes = 9 * 1024 + MaxCycleReferenceBytes
private const val RecoveryFormat = 1
private const val RecoveryWithCycle = 2
private const val MaxOwnerFieldBytes = 256

/** Persisted Android catalog row and enrolled device. Native verifies the complete profile again. */
internal data class PersonalUiaRecoveryOwner(val profileId: String, val device: String)

internal fun PersonalUiaReceiptScope.recoveryOwner() = PersonalUiaRecoveryOwner(visit.id, deviceNodeId)

/** Transport reconnects preserve the checkpoint. Authority changes retire it. */
internal fun WorkspaceState.invalidatesPersonalUiaRecovery(next: WorkspaceState): Boolean =
    phase != ConnectionPhase.REVOKED && next.phase == ConnectionPhase.REVOKED ||
        profileCatalog.activeId != null && profileCatalog.activeId != next.profileCatalog.activeId ||
        profile != null && (profile != next.profile || sessionResetEpoch != next.sessionResetEpoch) ||
        deviceNodeId != null && deviceNodeId != next.deviceNodeId

/** No message text, admission challenge or permission survives the visit. */
internal class PersonalUiaCheckpoint(val native: ByteArray, val cycle: ByteArray?) {
    fun clear() {
        native.fill(0)
        cycle?.fill(0)
    }
}

/** This envelope is passed only to the enrollment-bound encrypted storage. */
internal object PersonalUiaRecoveryEnvelope {
    fun encode(owner: PersonalUiaRecoveryOwner, native: ByteArray, cycle: ByteArray? = null): ByteArray {
        require(native.size in 1..MaxNativeRecoveryBytes)
        require(cycle == null || cycle.size in 1..MaxCycleReferenceBytes)
        val profile = owner.profileId.encodeToByteArray()
        val device = owner.device.encodeToByteArray()
        require(profile.size in 1..MaxOwnerFieldBytes && device.size in 1..MaxOwnerFieldBytes)
        val extra = if (cycle == null) 0 else 2 + cycle.size
        val buffer = ByteBuffer.allocate(7 + profile.size + device.size + native.size + extra)
            .put((if (cycle == null) RecoveryFormat else RecoveryWithCycle).toByte())
            .putShort(profile.size.toShort()).put(profile)
            .putShort(device.size.toShort()).put(device)
            .putShort(native.size.toShort()).put(native)
        if (cycle != null) buffer.putShort(cycle.size.toShort()).put(cycle)
        return buffer.array()
    }

    fun decode(encoded: ByteArray, expected: PersonalUiaRecoveryOwner): PersonalUiaCheckpoint? {
        require(encoded.size in 1..MaxPersonalUiaRecoveryBytes)
        return DataInputStream(ByteArrayInputStream(encoded)).use { input ->
            val format = input.readUnsignedByte()
            require(format == RecoveryFormat || format == RecoveryWithCycle)
            if (input.ownerField() != expected.profileId || input.ownerField() != expected.device) return null
            val size = input.readUnsignedShort()
            require(size in 1..MaxNativeRecoveryBytes && size <= input.available())
            val offset = encoded.size - input.available()
            require(input.skipBytes(size) == size)
            val cycle = if (format == RecoveryWithCycle) {
                require(input.available() >= 2)
                val length = input.readUnsignedShort()
                require(length in 1..MaxCycleReferenceBytes && length == input.available())
                ByteArray(length).also(input::readFully)
            } else {
                require(input.available() == 0)
                null
            }
            PersonalUiaCheckpoint(encoded.copyOfRange(offset, offset + size), cycle)
        }
    }

    private fun DataInputStream.ownerField(): String {
        val size = readUnsignedShort()
        require(size in 1..MaxOwnerFieldBytes)
        val bytes = ByteArray(size).also(::readFully)
        return bytes.decodeToString(throwOnInvalidSequence = true)
    }
}

internal interface PersonalUiaRecoveryDisk {
    fun hasPendingReset(): Boolean
    fun hasPersonalUiaRecovery(): Boolean
    fun readPersonalUiaRecovery(): ByteArray?
    fun writePersonalUiaRecovery(plain: ByteArray)
    fun clearPersonalUiaRecovery()
}

internal enum class PersonalUiaRecoveryWrite { Recorded, Volatile, Unchanged }

/** Serializes writes and invalidation under the same lock as enrollment erasure. */
internal class PersonalUiaRecoveryStore(private val store: PersonalUiaRecoveryDisk, private val storage: Mutex) {
    private val revision = AtomicLong()
    fun next(): Long = revision.incrementAndGet()
    fun current(): Long = revision.get()

    suspend fun available(): Boolean = runOrNull {
        withContext(Dispatchers.IO) { storage.withLock { !store.hasPendingReset() && store.hasPersonalUiaRecovery() } }
    } == true

    suspend fun read(owner: PersonalUiaRecoveryOwner, ticket: Long): PersonalUiaCheckpoint? = runOrNull {
        withContext(Dispatchers.IO) {
            storage.withLock {
                if (ticket != current() || store.hasPendingReset()) return@withLock null
                readLocked(owner)
            }
        }
    }

    private fun readLocked(owner: PersonalUiaRecoveryOwner): PersonalUiaCheckpoint? {
        val bytes = store.readPersonalUiaRecovery() ?: return null
        return try { PersonalUiaRecoveryEnvelope.decode(bytes, owner) } finally { bytes.fill(0) }
    }

    private fun selectionOnlyLocked(owner: PersonalUiaRecoveryOwner, inspect: (ByteArray) -> Boolean): Boolean {
        val saved = readLocked(owner) ?: return false
        return try { saved.cycle == null && inspect(saved.native) } finally { saved.clear() }
    }

    /** A hint for the picker. The actual write checks the current record again. */
    suspend fun canReplaceUnopened(
        owner: PersonalUiaRecoveryOwner,
        ticket: Long,
        inspect: (ByteArray) -> Boolean,
    ): Boolean = runOrNull {
        withContext(Dispatchers.IO) {
            storage.withLock {
                ticket == current() && !store.hasPendingReset() &&
                    (!store.hasPersonalUiaRecovery() || selectionOnlyLocked(owner, inspect)) &&
                    ticket == current()
            }
        }
    } == true

    suspend fun replace(
        owner: PersonalUiaRecoveryOwner,
        native: ByteArray?,
        ticket: Long,
        protectUnopened: Boolean = false,
        preserveOnFailure: Boolean = false,
        cycle: ByteArray? = null,
        selectionOnly: ((ByteArray) -> Boolean)? = null,
    ): PersonalUiaRecoveryWrite {
        try {
            return runOrNull {
                withContext(Dispatchers.IO) {
                    storage.withLock {
                        if (ticket != current() || store.hasPendingReset()) {
                            return@withLock PersonalUiaRecoveryWrite.Unchanged
                        }
                        val replacing = protectUnopened && store.hasPersonalUiaRecovery()
                        if (replacing) {
                            if (native == null || selectionOnly == null || !selectionOnlyLocked(owner, selectionOnly)) {
                                return@withLock PersonalUiaRecoveryWrite.Unchanged
                            }
                            currentCoroutineContext().ensureActive()
                            if (ticket != current()) return@withLock PersonalUiaRecoveryWrite.Unchanged
                        }
                        if (native == null) {
                            if (cycle != null) return@withLock PersonalUiaRecoveryWrite.Unchanged
                            store.clearPersonalUiaRecovery()
                            return@withLock PersonalUiaRecoveryWrite.Volatile
                        }
                        try {
                            val bytes = PersonalUiaRecoveryEnvelope.encode(owner, native, cycle)
                            try { store.writePersonalUiaRecovery(bytes) } finally { bytes.fill(0) }
                            PersonalUiaRecoveryWrite.Recorded
                        } catch (cancelled: CancellationException) {
                            throw cancelled
                        } catch (_: Exception) {
                            // Resealing a pending receipt must preserve the previous
                            // encrypted lookup if the replacement cannot be committed.
                            if (replacing || preserveOnFailure || cycle != null) return@withLock PersonalUiaRecoveryWrite.Unchanged
                            store.clearPersonalUiaRecovery()
                            PersonalUiaRecoveryWrite.Volatile
                        }
                    }
                }
            } ?: PersonalUiaRecoveryWrite.Unchanged
        } finally {
            native?.fill(0)
        }
    }

    /** A later message and its preceding cycle share one encrypted file.
     * Never delete the only status selector while removing just the message. */
    suspend fun discardReceipt(
        keepCycle: Boolean,
        reseal: suspend (Long) -> PersonalUiaRecoveryWrite,
    ): Boolean {
        val ticket = next()
        val committed = if (keepCycle) reseal(ticket) == PersonalUiaRecoveryWrite.Recorded else clear(ticket)
        return committed && ticket == current()
    }

    suspend fun clear(ticket: Long): Boolean = runOrNull {
        withContext(Dispatchers.IO) {
            storage.withLock {
                if (ticket != current()) return@withLock false
                store.clearPersonalUiaRecovery()
                true
            }
        }
    } == true

    private suspend fun <T> runOrNull(operation: suspend () -> T): T? = try {
        operation()
    } catch (cancelled: CancellationException) {
        throw cancelled
    } catch (_: Exception) {
        null
    }
}
