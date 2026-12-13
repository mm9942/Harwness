package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Test
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.UiaProfile

class LocalPersonalUiaChoiceTest {
    private val offline = WorkspaceState(local = true, setupPending = false)

    @Test
    fun localDefinitionsCanBeListedWithoutAConnectionOrDeviceEnrollment() {
        assertEquals(LocalPersonalUiaSource(null, 0L, null), offline.localPersonalUiaSource())
        assertNull(offline.copy(local = false).localPersonalUiaSource())
        assertNull(offline.copy(setupPending = true).localPersonalUiaSource())
        assertNull(offline.copy(forgetting = true).localPersonalUiaSource())
        assertNull(offline.copy(stopping = true).localPersonalUiaSource())
        assertNull(offline.copy(phase = ConnectionPhase.REVOKED).localPersonalUiaSource())
    }

    @Test
    fun aLocalReadCannotFollowAnIdentityResetOrReplacementHost() {
        val state = offline.copy(deviceNodeId = "phone", generation = 4L, phase = ConnectionPhase.CONNECTED)
        val source = state.localPersonalUiaSource()
        assertEquals(LocalPersonalUiaSource("phone", 0L, 4L), source)
        assertNotEquals(source, state.copy(deviceNodeId = "other").localPersonalUiaSource())
        assertNotEquals(source, state.copy(sessionResetEpoch = 1L).localPersonalUiaSource())
        assertNotEquals(source, state.copy(generation = 5L).localPersonalUiaSource())
    }

    @Test
    fun keepStoreOrderAndLegacyNamesWithoutSelectingAnAmbiguousDefinition() {
        val profiles = listOf(
            UiaProfile(id = "active@1", name = "Zoe", active = true),
            UiaProfile(id = "legacy@1", name = "", active = false),
            UiaProfile(id = "duplicate@1", name = "A", active = false),
            UiaProfile(id = "duplicate@1", name = "B", active = false),
            UiaProfile(id = " ", name = "Blank", active = false),
            UiaProfile(id = "other@1", name = "Zoe", active = false),
        )
        assertEquals(
            listOf(
                LocalPersonalUiaChoice("active@1", "Zoe"),
                LocalPersonalUiaChoice("legacy@1", ""),
                LocalPersonalUiaChoice("other@1", "Zoe"),
            ),
            localPersonalUiaChoices(profiles),
        )
    }
}
