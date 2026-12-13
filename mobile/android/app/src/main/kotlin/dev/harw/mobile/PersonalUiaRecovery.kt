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
internal const val MaxPersonalUiaRecoveryBytes = 9 * 1024
private const val RecoveryFormat = 1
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

/** This envelope is passed only to the enrollment-bound encrypted storage. */
internal object PersonalUiaRecoveryEnvelope {
    fun encode(owner: PersonalUiaRecoveryOwner, native: ByteArray): ByteArray {
        require(native.size in 1..MaxNativeRecoveryBytes)
        val profile = owner.profileId.encodeToByteArray()
        val device = owner.device.encodeToByteArray()
        require(profile.size in 1..MaxOwnerFieldBytes && device.size in 1..MaxOwnerFieldBytes)
        return ByteBuffer.allocate(7 + profile.size + device.size + native.size)
            .put(RecoveryFormat.toByte())
            .putShort(profile.size.toShort()).put(profile)
            .putShort(device.size.toShort()).put(device)
            .putShort(native.size.toShort()).put(native)
            .array()
    }

    fun decode(encoded: ByteArray, expected: PersonalUiaRecoveryOwner): ByteArray? {
        require(encoded.size in 1..MaxPersonalUiaRecoveryBytes)
        return DataInputStream(ByteArrayInputStream(encoded)).use { input ->
            require(input.readUnsignedByte() == RecoveryFormat)
            if (input.ownerField() != expected.profileId || input.ownerField() != expected.device) return null
            val size = input.readUnsignedShort()
            require(size in 1..MaxNativeRecoveryBytes && size == input.available())
            ByteArray(size).also(input::readFully)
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

    suspend fun read(owner: PersonalUiaRecoveryOwner, ticket: Long): ByteArray? = runOrNull {
        withContext(Dispatchers.IO) {
            storage.withLock {
                if (ticket != current() || store.hasPendingReset()) return@withLock null
                readLocked(owner)
            }
        }
    }

    private fun readLocked(owner: PersonalUiaRecoveryOwner): ByteArray? {
        val bytes = store.readPersonalUiaRecovery() ?: return null
        return try { PersonalUiaRecoveryEnvelope.decode(bytes, owner) } finally { bytes.fill(0) }
    }

    private fun selectionOnlyLocked(owner: PersonalUiaRecoveryOwner, inspect: (ByteArray) -> Boolean): Boolean {
        val native = readLocked(owner) ?: return false
        return try { inspect(native) } finally { native.fill(0) }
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
                            store.clearPersonalUiaRecovery()
                            return@withLock PersonalUiaRecoveryWrite.Volatile
                        }
                        try {
                            val bytes = PersonalUiaRecoveryEnvelope.encode(owner, native)
                            try { store.writePersonalUiaRecovery(bytes) } finally { bytes.fill(0) }
                            PersonalUiaRecoveryWrite.Recorded
                        } catch (cancelled: CancellationException) {
                            throw cancelled
                        } catch (_: Exception) {
                            // Resealing a pending receipt must preserve the previous
                            // encrypted lookup if the replacement cannot be committed.
                            if (replacing || preserveOnFailure) return@withLock PersonalUiaRecoveryWrite.Unchanged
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
