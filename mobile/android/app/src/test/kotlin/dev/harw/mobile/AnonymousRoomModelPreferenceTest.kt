package dev.harw.mobile

import android.app.Application
import androidx.test.core.app.ApplicationProvider
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(application = Application::class, sdk = [35])
class AnonymousRoomModelPreferenceTest {
    private val context = ApplicationProvider.getApplicationContext<Application>()
    private val first = LocalUiaProfile.parse("a".repeat(64))!!
    private val second = LocalUiaProfile.parse("b".repeat(64))!!
    private val prefs = context.getSharedPreferences("local_uia_rooms", 0)

    @After fun cleanup() {
        AnonymousRoomModelPreference(context, first).erase()
        AnonymousRoomModelPreference(context, second).erase()
        prefs.edit().remove("epoch_${first.key}").remove("epoch_${second.key}").commit()
    }

    @Test fun choiceSurvivesReopenIsProfileScopedAndResetInvalidatesIt() {
        val firstChoice = AnonymousRoomModelPreference(context, first)
        firstChoice.write("own-0123456789")
        assertEquals("own-0123456789", AnonymousRoomModelPreference(context, first).read())
        assertNull(AnonymousRoomModelPreference(context, second).read())
        prefs.edit().putLong("epoch_${first.key}", 1L).commit()
        assertNull(AnonymousRoomModelPreference(context, first).read())
        // A write started before reset cannot revive its old selection.
        assertThrows(IllegalStateException::class.java) { firstChoice.write("old-model", epoch = 0L) }
        assertNull(firstChoice.read())
        firstChoice.write("new-model")
        assertEquals("new-model", firstChoice.read())
        firstChoice.write(null)
        assertNull(firstChoice.read())
    }

    @Test fun rejectsPathsAndUnreadableFilesInsteadOfFallingBack() {
        assertTrue(validAnonymousModelId("qwen3.5-9b-iq4xs"))
        assertFalse(validAnonymousModelId("/tmp/private.gguf"))
        assertFalse(validAnonymousModelId("provider/model"))
        val choice = AnonymousRoomModelPreference(context, first)
        assertThrows(IllegalArgumentException::class.java) { choice.write("provider/model") }
        context.noBackupFilesDir.resolve("private-room-model-${first.key}").writeText("invalid")
        assertThrows(Exception::class.java) { choice.read() }
    }
}
