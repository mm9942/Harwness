package dev.harw.mobile

import java.nio.file.Files
import java.util.UUID
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

class LocalUiaDevProfilesTest {
    @get:Rule val tmp = TemporaryFolder()
    private val local = LocalUiaProfile.parse("a".repeat(64))!!
    private val another = LocalUiaProfile.parse("b".repeat(64))!!

    @Test fun visibleOnlyWithDebugOptInAndVerifiedLocalRuntime() {
        assertFalse(showLocalUiaDev(false, true, local))
        assertFalse(showLocalUiaDev(true, false, local))
        assertFalse(showLocalUiaDev(true, true, null))
        assertTrue(showLocalUiaDev(true, true, local))
        assertNull(LocalUiaProfile.parse("../bad"))
    }

    @Test fun restartReopensOnlyTheRegisteredProfileAndNeverAllocates() {
        val base = tmp.root.toPath()
        val registry = LocalUiaDevProfiles(base) {}
        assertNull(registry.lookup(local))
        assertEquals(0, tmp.root.listFiles()!!.size)
        val expected = VaultPinScope(UUID.randomUUID(), 1)
        registry.allocate(local) { expected }
        val restarted = LocalUiaDevProfiles(base) {}
        assertEquals(expected, restarted.lookup(local))
        assertNull(restarted.lookup(another))
        assertThrows(Exception::class.java) { restarted.allocate(local) { error("no re-enrollment") } }
    }

    @Test fun interruptedRegistrationIsRecoveryOnly() {
        val set = LocalUiaDevProfiles(tmp.root.toPath()) {}
        assertThrows(Exception::class.java) { set.allocate(local) { throw java.io.IOException("interruption") } }
        assertThrows(Exception::class.java) { set.lookup(local) }
        assertThrows(Exception::class.java) { set.allocate(local) { error("cannot overwrite") } }
    }

    @Test fun resetRetainsExactScopeForRetryAndLeavesOtherProfilesIntact() {
        val registry = LocalUiaDevProfiles(tmp.root.toPath()) {}
        val selected = VaultPinScope(UUID.randomUUID(), 1)
        val other = VaultPinScope(UUID.randomUUID(), 1)
        registry.allocate(local) { selected }
        registry.allocate(another) { other }

        assertThrows(java.io.IOException::class.java) {
            registry.eraseVault(local) { throw java.io.IOException("interrupted") }
        }
        assertThrows(java.io.IOException::class.java) { registry.lookup(local) }
        registry.eraseVault(local) { assertEquals(selected, it) }

        assertNull(registry.lookup(local))
        assertEquals(other, registry.lookup(another))
    }

    @Test fun backOrBackgroundRevokesLateSessionAndNeverRestoresIt() {
        for (exit in listOf("back", "pause")) {
            val lease = LocalUiaRouteFence()
            var revokes = 0
            lease.close()
            assertFalse(exit, lease.admit { revokes++ })
            assertEquals(1, revokes)
            assertFalse(lease.active())
        }
    }

    @Test fun cancellingPinErasesVolatileDraftAndDoesNotRestoreIt() {
        val digits = PinDigits()
        repeat(8) { digits.add(it) }
        assertEquals(8, digits.count)
        digits.clear()
        assertEquals(0, digits.count)
        assertTrue(digits.take().isEmpty())
    }

    @Test fun pinDigitsRejectSquareCornersAndExpandedTouchMargins() {
        for (size in listOf(40, 48, 67, 144)) {
            val center = size / 2f
            assertTrue(insidePinDigit(size, size, center, center))
            assertTrue(insidePinDigit(size, size, 0.5f, center))
            assertTrue(insidePinDigit(size, size, center, size - 0.5f))
            for (x in listOf(1f, size - 1f)) {
                for (y in listOf(1f, size - 1f)) assertFalse(insidePinDigit(size, size, x, y))
            }
            assertFalse(insidePinDigit(size, size, -0.5f, center))
            assertFalse(insidePinDigit(size, size, center, size + 0.5f))
        }
        assertFalse(insidePinDigit(0, 0, 0f, 0f))
    }

    @Test fun pinDigitsDisableAtTheKnownLengthOrCapacityAndReenableAfterDeletion() {
        val digits = PinDigits()
        repeat(8) { digits.add(it) }
        assertFalse(digits.canAdd(8))
        assertTrue(digits.canAdd(null))
        repeat(8) { digits.add(it) }
        assertFalse(digits.canAdd(null))
        digits.erase()
        assertTrue(digits.canAdd(null))
        digits.clear()
        assertTrue(digits.canAdd(8))
    }
}
