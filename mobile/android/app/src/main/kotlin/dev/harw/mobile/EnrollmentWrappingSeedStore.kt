package dev.harw.mobile

import java.security.MessageDigest
import java.security.SecureRandom
import javax.crypto.Cipher
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * A protected native owner's pre-wrapper commitment to its existing owner,
 * partition, OS installation, carrier and separate intent/result key roles.
 * It deliberately excludes the not-yet-derived wrapping public key. This is
 * correlation data, not a credential, enrollment or permission. No Binder or
 * provider input may select this binding.
 */
@JvmInline
internal value class EnrollmentWrappingBinding private constructor(val hex: String) {
    companion object {
        fun parse(hex: String): EnrollmentWrappingBinding? =
            if (hex.length == 64 && hex.all { it in '0'..'9' || it in 'a'..'f' } && hex.any { it != '0' }) {
                EnrollmentWrappingBinding(hex)
            } else null
    }
}

internal enum class EnrollmentWrappingState { Absent, Ready, Broken }

/** Private, dedicated wrapping role; never the carrier or a provider key. */
internal interface EnrollmentWrappingDisk {
    fun state(binding: EnrollmentWrappingBinding): EnrollmentWrappingState
    /** Atomically reject any existing key, record or interrupted record. */
    fun create(binding: EnrollmentWrappingBinding, seed: ByteArray)
    /** Read only; never generates or repairs a missing key. */
    fun open(binding: EnrollmentWrappingBinding): ByteArray
}

/** No plaintext result, generic signing, or automatic re-enrollment. */
internal class EnrollmentWrappingSeedStore(private val disk: EnrollmentWrappingDisk) {
    // Same-process serialization is shared between store instances. The actual
    // Android adapter additionally fences create against other processes.
    fun createOnce(
        expected: EnrollmentWrappingBinding,
        current: () -> EnrollmentWrappingBinding?,
        claimCreate: () -> Boolean,
    ): Boolean = synchronized(Lock) {
        try {
            if (current() != expected || disk.state(expected) != EnrollmentWrappingState.Absent ||
                !claimCreate() || current() != expected || disk.state(expected) != EnrollmentWrappingState.Absent) {
                return@synchronized false
            }
            val seed = ByteArray(EnrollmentWrappingEnvelope.SeedBytes)
            try {
                SecureRandom().nextBytes(seed)
                disk.create(expected, seed)
                if (disk.state(expected) != EnrollmentWrappingState.Ready || current() != expected) return@synchronized false
                val saved = disk.open(expected)
                try {
                    MessageDigest.isEqual(seed, saved) && current() == expected
                } finally { saved.fill(0) }
            } finally { seed.fill(0) }
        } catch (_: Exception) { false }
    }

    /**
     * Only the trusted in-process owner may prepare a native wrapper with this
     * short-lived seed. Do not retain it or perform a transfer/signature in the
     * callback. A false result invalidates its tentative wrapper. Native code
     * must independently verify the expected public wrapping-key fingerprint
     * against protected owner state before using a restored key.
     */
    fun withExisting(
        expected: EnrollmentWrappingBinding,
        current: () -> EnrollmentWrappingBinding?,
        prepareNative: (ByteArray) -> Unit,
    ): Boolean = synchronized(Lock) {
        try {
            if (current() != expected || disk.state(expected) != EnrollmentWrappingState.Ready) return@synchronized false
            val seed = disk.open(expected)
            try {
                if (seed.size != EnrollmentWrappingEnvelope.SeedBytes || current() != expected) return@synchronized false
                prepareNative(seed)
                current() == expected && disk.state(expected) == EnrollmentWrappingState.Ready
            } finally { seed.fill(0) }
        } catch (_: Exception) { false }
    }

    private companion object { val Lock = Any() }
}

/** AES-GCM envelope used with an Android Keystore AES key in production. */
internal object EnrollmentWrappingEnvelope {
    const val SeedBytes = 32
    private const val IvBytes = 12
    private const val TagBytes = 16
    private const val Version: Byte = 1
    const val RecordBytes = 1 + IvBytes + SeedBytes + TagBytes
    private const val Transformation = "AES/GCM/NoPadding"

    private fun aad(binding: EnrollmentWrappingBinding) =
        ("harwness.companion.enrollment.wrapping.v1\u0000" + binding.hex).encodeToByteArray()

    fun seal(key: SecretKey, binding: EnrollmentWrappingBinding, seed: ByteArray): ByteArray {
        require(seed.size == SeedBytes)
        val cipher = Cipher.getInstance(Transformation).apply {
            init(Cipher.ENCRYPT_MODE, key)
            updateAAD(aad(binding))
        }
        check(cipher.iv.size == IvBytes)
        return (byteArrayOf(Version) + cipher.iv + cipher.doFinal(seed)).also { check(it.size == RecordBytes) }
    }

    fun open(key: SecretKey, binding: EnrollmentWrappingBinding, blob: ByteArray): ByteArray {
        require(blob.size == RecordBytes && blob[0] == Version)
        val cipher = Cipher.getInstance(Transformation).apply {
            init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(TagBytes * 8, blob, 1, IvBytes))
            updateAAD(aad(binding))
        }
        val seed = cipher.doFinal(blob, 1 + IvBytes, blob.size - 1 - IvBytes)
        if (seed.size != SeedBytes) {
            seed.fill(0)
            error("Invalid enrollment wrapping state")
        }
        return seed
    }
}
