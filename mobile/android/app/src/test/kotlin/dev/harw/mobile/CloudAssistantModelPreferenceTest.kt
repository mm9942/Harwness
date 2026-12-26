package dev.harw.mobile

import android.app.Application
import androidx.test.core.app.ApplicationProvider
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

    @Test fun savedProfileServerAndDeviceAreIsolated() {
        preference.write("model-a")
        val others = listOf(owner.copy(profileId = "profile-b"), owner.copy(serverId = "other"),
            owner.copy(serverKey = "other-key"), owner.copy(deviceId = "other-device"))
        others.forEach {
            assertNotEquals(owner.key(), it.key())
            assertNull(CloudAssistantModelPreference(context, it).read())
        }
    }

    @Test fun restoredModelRequiresCurrentCatalogConfirmation() {
        assertFalse(cloudModelMissing("model-a", null, true))
        assertFalse(cloudModelMissing("model-a", listOf("model-a"), true))
        assertTrue(cloudModelMissing("model-a", emptyList(), true))
        assertTrue(cloudModelMissing("model-a", null, false))
        assertFalse(cloudModelConfirmed("model-a", null, true))
        assertFalse(cloudModelConfirmed("model-a", listOf("other"), true))
        assertFalse(cloudModelConfirmed("model-a", listOf("model-a"), false))
        assertTrue(cloudModelConfirmed("model-a", listOf("model-a"), true))
        assertTrue(cloudModelConfirmed(null, null, false))
    }

    @Test fun corruptSelectionDoesNotBecomeDefault() {
        context.noBackupFilesDir.resolve("cloud-assistant-model-${owner.key()}").writeText("invalid")
        assertThrows(Exception::class.java) { preference.read() }
    }
}
