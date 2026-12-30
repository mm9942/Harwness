package dev.harw.mobile

import org.junit.Assert.*
import org.junit.Test
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey

class EnrollmentWrappingSeedStoreTest {
    private val a = requireNotNull(EnrollmentWrappingBinding.parse("01".repeat(32)))
    private val b = requireNotNull(EnrollmentWrappingBinding.parse("02".repeat(32)))
    private class Disk : EnrollmentWrappingDisk {
        val keys = mutableMapOf<EnrollmentWrappingBinding, SecretKey>()
        val records = mutableMapOf<EnrollmentWrappingBinding, ByteArray>()
        var failAfterKey = false
        override fun state(binding: EnrollmentWrappingBinding): EnrollmentWrappingState = when {
            keys.containsKey(binding) && records.containsKey(binding) -> EnrollmentWrappingState.Ready
            keys.containsKey(binding) || records.containsKey(binding) -> EnrollmentWrappingState.Broken
            else -> EnrollmentWrappingState.Absent
        }
        override fun create(binding: EnrollmentWrappingBinding, seed: ByteArray) {
            check(state(binding) == EnrollmentWrappingState.Absent)
            val key = KeyGenerator.getInstance("AES").apply { init(256) }.generateKey()
            keys[binding] = key
            if (failAfterKey) error("interrupted")
            records[binding] = EnrollmentWrappingEnvelope.seal(key, binding, seed)
        }
        override fun open(binding: EnrollmentWrappingBinding): ByteArray =
            EnrollmentWrappingEnvelope.open(requireNotNull(keys[binding]), binding, requireNotNull(records[binding]))
    }

    @Test fun exactScopeAndImmutableCreateWithRealAes() {
        val disk = Disk()
        val store = EnrollmentWrappingSeedStore(disk)
        var claims = 0
        var live = a
        assertTrue(store.createOnce(a, { live }, { claims++; true }))
        assertFalse(store.createOnce(a, { live }, { claims++; true }))
        assertEquals(1, claims)
        var borrowed: ByteArray? = null
        var first: ByteArray? = null
        assertTrue(store.withExisting(a, { live }, { seed -> borrowed = seed; first = seed.copyOf() }))
        assertTrue(borrowed!!.all { it == 0.toByte() })
        assertTrue(store.withExisting(a, { live }, { assertArrayEquals(first, it) }))
        assertFalse(store.withExisting(b, { live }, { fail("foreign scope") }))
        live = b
        assertTrue(store.createOnce(b, { live }, { true }))
        assertTrue(store.withExisting(b, { live }, { assertFalse(first!!.contentEquals(it)) }))
        // Attacker swaps ciphertext and also possesses a matching copied key:
        // the AAD still binds the original owner/partition commitment.
        disk.keys[b] = requireNotNull(disk.keys[a])
        disk.records[b] = requireNotNull(disk.records[a]).copyOf()
        assertFalse(store.withExisting(b, { live }, { fail("swapped ciphertext") }))
        first!!.fill(0)
    }

    @Test fun interruptedAndMissingKeyNeverRegenerated() {
        val disk = Disk()
        val store = EnrollmentWrappingSeedStore(disk)
        disk.failAfterKey = true
        assertFalse(store.createOnce(a, { a }, { true }))
        disk.failAfterKey = false
        assertFalse(store.createOnce(a, { a }, { fail("broken key slot claimed"); true }))
        assertFalse(store.withExisting(a, { a }, { fail("broken key slot opened") }))
        assertTrue(store.createOnce(b, { b }, { true }))
        disk.keys.remove(b)
        assertFalse(store.createOnce(b, { b }, { fail("missing key regenerated"); true }))
        assertFalse(store.withExisting(b, { b }, { fail("missing key opened") }))
    }

    @Test fun authorityChangesAndConsumerFailureClearBorrowedSeed() {
        val disk = Disk()
        val store = EnrollmentWrappingSeedStore(disk)
        var live: EnrollmentWrappingBinding? = a
        assertFalse(store.createOnce(a, { live }, { live = null; true }))
        assertEquals(EnrollmentWrappingState.Absent, disk.state(a))
        live = a
        assertTrue(store.createOnce(a, { live }, { true }))
        var borrowed: ByteArray? = null
        assertFalse(store.withExisting(a, { live }, { borrowed = it; live = null }))
        assertTrue(borrowed!!.all { it == 0.toByte() })
        live = a
        assertFalse(store.withExisting(a, { live }, { borrowed = it; error("consumer failure") }))
        assertTrue(borrowed!!.all { it == 0.toByte() })
        assertNull(EnrollmentWrappingBinding.parse("00".repeat(32)))
        assertNull(EnrollmentWrappingBinding.parse("../escape"))
    }
}
