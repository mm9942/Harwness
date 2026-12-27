package dev.harw.mobile

import android.app.Application
import androidx.test.core.app.ApplicationProvider
import java.io.DataOutputStream
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(application = Application::class, sdk = [35])
class CloudAssistantModelPreferenceTest {
    private val context = ApplicationProvider.getApplicationContext<Application>()
    private val owner = CloudAssistantModelOwner("profile-a", "server", "key", "device")
    private val preference = CloudAssistantModelPreference(context, owner)

    @After fun cleanup() { preference.write(null) }

    @Test fun selectedModelSurvivesReopenAndResetRestoresDefault() {
        preference.write("provider/example")
        assertEquals("provider/example", CloudAssistantModelPreference(context, owner).read())
        preference.write(null)
        assertNull(CloudAssistantModelPreference(context, owner).read())
    }

    @Test fun secondWindowInvalidatesOldPickerAndComposerEvenAfterSwitchingBack() {
        val other = owner.copy()
        val secondWindow = CloudAssistantModelPreference(context, other)
        preference.write("provider/a")
        val shown = CloudAssistantModelSnapshot(owner, owner.revision.value, preference.read())
        val otherProfile = owner.copy(profileId = "profile-b")
        val unrelated = CloudAssistantModelSnapshot(otherProfile, otherProfile.revision.value, null)
        assertTrue(shown.current(other))
        assertFalse(shown.current(otherProfile))
        assertFalse(shown.current(null))
        secondWindow.write("provider/b", shown.revision)
        assertFalse(shown.current(owner))
        assertTrue(unrelated.current(otherProfile))
        assertThrows(IllegalStateException::class.java) { preference.write(null, shown.revision) }
        assertEquals("provider/b", preference.read())
        secondWindow.write("provider/a")
        assertEquals(shown.model, preference.read())
        assertFalse(shown.current(owner))
        val fresh = CloudAssistantModelSnapshot(owner, owner.revision.value, preference.read())
        secondWindow.write(null, fresh.revision)
        assertFalse(fresh.current(owner))
        assertNull(preference.read())
    }

    @Test fun interruptedFirstWriteRequiresAnExplicitChoice() {
        val revision = owner.revision.value
        val partial = context.noBackupFilesDir.resolve("cloud-assistant-model-${owner.key()}.new")
        partial.writeText("interrupted")
        assertThrows(Exception::class.java) { preference.read() }
        assertThrows(IllegalArgumentException::class.java) { preference.write("\n") }
        assertEquals(revision, owner.revision.value)
        preference.write(null, revision)
        assertFalse(partial.exists())
        assertNull(preference.read())
    }

    @Test fun failedVerificationInvalidatesBothWindowsUntilAnExplicitSave() {
        preference.write("provider/a")
        val secondOwner = owner.copy()
        val secondWindow = CloudAssistantModelPreference(context, secondOwner)
        val shown = CloudAssistantModelSnapshot(owner, owner.revision.value, preference.read())
        assertThrows(java.io.IOException::class.java) {
            secondOwner.change(shown.revision) {
                // Replacement can succeed before the final read reports an I/O failure.
                check(context.noBackupFilesDir.resolve("cloud-assistant-model-${owner.key()}").delete())
                throw java.io.IOException("could not verify deletion")
            }
        }
        assertFalse(shown.current(owner))
        assertThrows(IllegalStateException::class.java) { preference.read() }
        assertThrows(IllegalStateException::class.java) { secondWindow.read() }
        secondWindow.write("provider/b")
        assertEquals("provider/b", preference.read())
    }

    @Test fun savedProfileServerAndDeviceAreIsolated() {
        preference.write("provider/model-a")
        val others = listOf(owner.copy(profileId = "profile-b"), owner.copy(serverId = "other"),
            owner.copy(serverKey = "other-key"), owner.copy(deviceId = "other-device"))
        others.forEach {
            assertNotEquals(owner.key(), it.key())
            assertNull(CloudAssistantModelPreference(context, it).read())
        }
    }

    @Test fun restoredModelRequiresCurrentCatalogConfirmation() {
        val selected = "A/m"
        assertFalse(cloudModelMissing(selected, null, true))
        assertFalse(cloudModelMissing(selected, listOf("B/m", selected), true))
        assertTrue(cloudModelMissing(selected, emptyList(), true))
        assertTrue(cloudModelMissing(selected, null, false))
        assertFalse(cloudModelConfirmed(selected, null, true))
        assertFalse(cloudModelConfirmed(selected, listOf("B/m"), true))
        assertFalse(cloudModelConfirmed(selected, listOf(selected), false))
        assertFalse(cloudModelConfirmed(selected, listOf(selected, selected), true))
        assertTrue(cloudModelConfirmed(selected, listOf("B/m", selected), true))
        assertTrue(cloudModelConfirmed(null, null, false))
    }

    @Test fun bareLegacyModelNeedsAChoiceEvenIfItAppearsInTheCatalog() {
        val file = context.noBackupFilesDir.resolve("cloud-assistant-model-${owner.key()}")
        DataOutputStream(file.outputStream()).use { it.writeInt(1); it.writeUTF("m") }
        val catalog = listOf("m", "A/m", "B/m")
        assertEquals(listOf("A/m", "B/m"), cloudModelOptions(catalog))
        assertEquals(listOf("B/m"), cloudModelOptions(catalog + "A/m"))
        assertThrows(IllegalStateException::class.java) { preference.read() }
        assertThrows(IllegalArgumentException::class.java) { preference.write("m") }
        assertFalse(cloudModelConfirmed("m", catalog, true))
        assertTrue(cloudModelMissing("m", catalog, true))
        preference.write("A/m")
        val saved = CloudAssistantModelPreference(context, owner).read()
        assertEquals("A/m", saved)
        assertTrue(cloudModelConfirmed(saved, catalog.reversed(), true))
        assertFalse(cloudModelConfirmed(saved, listOf("B/m"), true))
    }

    @Test fun routeValidationKeepsNestedModelIdsAndMatchesWireLimits() {
        assertTrue(validCloudAssistantModel("api_1.eu-test/publisher/model:tag"))
        assertTrue(validCloudAssistantModel("a".repeat(128) + "/" + "m".repeat(255)))
        for (invalid in listOf("m", "/m", "api/", "api name/m", "api/m,n", "api/m n", "ä/m", "api/é",
            "a".repeat(129) + "/m", "a/" + "m".repeat(383))) {
            assertFalse(invalid, validCloudAssistantModel(invalid))
        }
    }

    @Test fun corruptSelectionDoesNotBecomeDefault() {
        context.noBackupFilesDir.resolve("cloud-assistant-model-${owner.key()}").writeText("invalid")
        assertThrows(Exception::class.java) { preference.read() }
    }
}
