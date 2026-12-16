package dev.harw.mobile

import org.junit.Assert.assertEquals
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
        assertEquals(remembered, restored.select(pinned.id, restored.rows.first()))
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
