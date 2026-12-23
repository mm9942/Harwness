package dev.harw.mobile

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Test

class SessionProfileCatalogTest {
    private val worker = FleetWorkerBinding(
        "fleet", "predecessor", "owner-pin", "owner-onion", 1uL,
        "worker", "worker-pin", "control-onion",
    )

    @Test fun firstWriteRetainsTheLegacySourceAndRoundTripsAnIndependentWorker() {
        val original = """{"label":"Original"}"""
        val legacy = SessionProfileCatalog.decode(original.encodeToByteArray())
        val pinned = SavedSessionProfile("worker-a", """{"label":"Worker"}""", worker)
        val remembered = legacy.remember(pinned)
        assertEquals(original, remembered.active?.document)
        val selected = remembered.select(legacy.activeId, pinned)
        val restored = SessionProfileCatalog.decode(selected.encode())
        assertEquals(pinned, restored.active)
        assertEquals(original, restored.rows.first().document)
        assertEquals(remembered.copy(recoveryGeneration = 2L), restored.select(pinned.id, restored.rows.first()))
    }

    @Test fun failedOrInterruptedSelectionNeverErasesThePublishedCheckpoint() {
        val a = SavedSessionProfile("a", "{}")
        val b = SavedSessionProfile("b", "{}")
        val original = SessionProfileCatalog(listOf(a, b), a.id)
        val next = original.select(a.id, b)
        val receipt = byteArrayOf(7)
        val slots = arrayOf<ByteArray?>(receipt, byteArrayOf(9))
        val erase: (Int) -> Unit = { slots[it] = null }
        var disk = original.encode()
        fun restart() = SessionProfileCatalog.decode(disk)

        assertThrows(IllegalStateException::class.java) {
            original.commitWithRecovery(next, erase) { error("stopped before selector commit") }
        }
        assertEquals(original, restart())
        assertArrayEquals(receipt, slots[restart().recoverySlot])
        assertNull(slots[next.recoverySlot])

        assertThrows(IllegalStateException::class.java) {
            original.commitWithRecovery(next, erase) {
                disk = it
                error("stopped after selector commit")
            }
        }
        assertEquals(next, restart())
        assertNull(slots[restart().recoverySlot])
        assertArrayEquals(receipt, slots[original.recoverySlot])

        // Even if cleanup never ran, switching back cannot revive the old generation.
        slots[next.recoverySlot] = byteArrayOf(8)
        val back = restart().select(b.id, a)
        restart().commitWithRecovery(back, erase) { disk = it }
        assertEquals(back, restart())
        assertNull(slots[restart().recoverySlot])
        assertNull(slots[next.recoverySlot])
        val legacy = "original-aad".encodeToByteArray()
        assertArrayEquals(legacy, original.recoveryAssociatedData(legacy))
        assertFalse(back.recoveryAssociatedData(legacy).contentEquals(original.recoveryAssociatedData(legacy)))
    }

    @Test fun editsOfInactiveRowsKeepTheGenerationAndUnboundChangesFailBeforeErasure() {
        val a = SavedSessionProfile("a", "{}")
        val b = SavedSessionProfile("b", "{}")
        val selected = SessionProfileCatalog().remember(a).select(null, a)
        val next = selected.remember(b).select(a.id, a)
        selected.commitWithRecovery(next, { error("active checkpoint erased") }) {
            assertEquals(next, SessionProfileCatalog.decode(it))
        }
        assertEquals(selected, next.forget(a.id, b))
        assertEquals(2L, next.forget(a.id, a).recoveryGeneration)
        var touched = false
        assertThrows(IllegalStateException::class.java) {
            next.commitWithRecovery(next.copy(activeId = b.id), { touched = true }) { touched = true }
        }
        assertFalse(touched)
        assertThrows(ArithmeticException::class.java) {
            next.copy(recoveryGeneration = Long.MAX_VALUE).select(a.id, b)
        }
        val invalid = next.encode()
        invalid.fill(0, 4, 12)
        assertThrows(IllegalArgumentException::class.java) { SessionProfileCatalog.decode(invalid) }
    }

    @Test fun staleReviewAndDifferentControlIdentityCannotSelectOrOverwrite() {
        val pinned = SavedSessionProfile("worker-a", """{"label":"Worker A"}""", worker)
        val other = SavedSessionProfile("worker-b", """{"label":"Worker B"}""", worker.copy(pin = "new-pin"))
        val catalog = SessionProfileCatalog().remember(pinned).remember(other)
        assertThrows(IllegalStateException::class.java) {
            catalog.select(null, pinned.copy(worker = other.worker))
        }
        assertThrows(IllegalStateException::class.java) {
            catalog.remember(pinned.copy(document = other.document))
        }
        assertThrows(IllegalStateException::class.java) {
            catalog.select(pinned.id, other)
        }
    }

    @Test fun forgettingTheSelectedWorkerNeverSelectsAnotherSource() {
        val pinned = SavedSessionProfile("worker-a", """{"label":"Worker A"}""", worker)
        val other = SavedSessionProfile("worker-b", """{"label":"Worker B"}""", worker.copy(node = "other-node"))
        val selected = SessionProfileCatalog().remember(pinned).remember(other).select(null, pinned)
        val forgotten = selected.forget(pinned.id, pinned)
        assertNull(forgotten.active)
        assertEquals(listOf(other), SessionProfileCatalog.decode(forgotten.encode()).rows)
        assertThrows(IllegalStateException::class.java) { forgotten.select(null, pinned) }
    }

    @Test fun corruptOrTruncatedCatalogCannotBeParsedAsLegacy() {
        val valid = SessionProfileCatalog().encode()
        assertThrows(IllegalArgumentException::class.java) {
            SessionProfileCatalog.decode(valid.copyOf(3))
        }
        assertThrows(IllegalArgumentException::class.java) {
            SessionProfileCatalog.decode(valid + byteArrayOf(0))
        }
    }
}
