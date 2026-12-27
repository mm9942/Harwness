package dev.harw.mobile

import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.LocalAssistantSetup

class AssistantSettingsScreenTest {
    @Test
    fun anOldRoomConfirmationCannotReplaceANewerModelEvenAfterSwitchingBack() = runBlocking {
        var stored = "provider/a"
        val opened = localUiaModelRevision.value
        fun acceptStaleModel(): Boolean {
            stored = "provider/stale"
            return true
        }
        assertTrue(writeLocalUiaIfCurrent(opened) {
            stored = "local-gguf/b"
            true
        })
        assertFalse(writeLocalUiaIfCurrent(opened, ::acceptStaleModel))
        assertEquals("local-gguf/b", stored)
        assertTrue(writeLocalUiaIfCurrent(localUiaModelRevision.value) {
            stored = "provider/a"
            true
        })
        assertFalse(writeLocalUiaIfCurrent(opened, ::acceptStaleModel))
        assertEquals("provider/a", stored)
    }

    @Test
    fun anUnconfirmedAssignmentInvalidatesRoomAndInheritedChatChoices() = runBlocking {
        val room = localUiaModelRevision.value
        val chat = localChatModelRevision.value
        assertFalse(writeLocalUiaIfCurrent(room) { false })
        assertEquals(room, localUiaModelRevision.value)
        val failedApproval = IllegalStateException("approval write failed after the model changed")
        val result = runCatching { writeLocalUiaIfCurrent(room) { throw failedApproval } }
        assertEquals(failedApproval, result.exceptionOrNull())
        assertEquals(room + 1, localUiaModelRevision.value)
        assertEquals(chat + 1, localChatModelRevision.value)
        assertFalse(writeLocalUiaIfCurrent(room) { error("stale callback ran") })
    }

    private fun state(
        connected: Boolean = true,
        loading: Boolean = false,
        count: Int? = 2,
        chosen: Boolean = false,
        hasSetting: Boolean = false,
    ) = cloudUiaPageState(connected, loading, count, chosen, hasSetting)

    @Test
    fun everyCloudStateIsDistinct() {
        assertEquals(CloudUiaPageState.NoSource, state(connected = false))
        assertEquals(CloudUiaPageState.Loading, state(loading = true, count = null))
        assertEquals(CloudUiaPageState.Failed, state(count = null))
        assertEquals(CloudUiaPageState.Empty, state(count = 0))
        assertEquals(CloudUiaPageState.NotSet, state())
        assertEquals(CloudUiaPageState.Chosen, state(chosen = true, hasSetting = true))
    }

    @Test
    fun aStoredChoiceThatIsNotListedIsMissingEvenWithoutRows() {
        assertEquals(CloudUiaPageState.Missing, state(hasSetting = true))
        assertEquals(CloudUiaPageState.Missing, state(count = 0, hasSetting = true))
        // An unreadable list says nothing about the stored choice.
        assertEquals(CloudUiaPageState.Failed, state(count = null, hasSetting = true))
    }

    @Test
    fun missingConnectionWinsOverAnOldList() {
        assertEquals(CloudUiaPageState.NoSource, state(connected = false, loading = true, chosen = true, hasSetting = true))
    }

    private fun setup(
        uiaId: String? = "uia-a",
        available: Boolean = true,
        model: String? = "route/vendor/model",
        effort: String? = "high",
    ) = LocalAssistantSetup(uiaId, "Fixture", available, model, effort)

    @Test
    fun aWriteTakesTheOtherHalfFromTheLatestRead() {
        assertEquals("route/vendor/model" to "low", setup().withChange("uia-a", LocalUiaChange.Effort("low")))
        assertEquals("other/model" to "high", setup().withChange("uia-a", LocalUiaChange.Model("other/model")))
        // The effort tap was made while the old model was still on screen.
        val saved = setup(model = "new/model")
        assertEquals("new/model" to "max", saved.withChange("uia-a", LocalUiaChange.Effort("max")))
    }

    @Test
    fun nullClearsOnlyTheChangedHalf() {
        assertEquals(null to "high", setup().withChange("uia-a", LocalUiaChange.Model(null)))
        assertEquals("route/vendor/model" to null, setup().withChange("uia-a", LocalUiaChange.Effort(null)))
    }

    @Test
    fun anotherOrUnavailableUiaIsNeverWritten() {
        val change = LocalUiaChange.Effort("low")
        assertNull(setup(uiaId = "uia-b").withChange("uia-a", change))
        assertNull(setup(uiaId = null).withChange("uia-a", change))
        assertNull(setup(available = false).withChange("uia-a", change))
    }
}
