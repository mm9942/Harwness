package dev.harw.mobile

import android.app.Application
import android.content.ClipboardManager
import androidx.compose.foundation.layout.Column
import androidx.compose.material3.MaterialTheme
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.test.core.app.ApplicationProvider
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(application = Application::class, sdk = [35], qualifiers = "de-w320dp-h480dp-mdpi")
class AssistantMessageRecoveryTest {
    @get:Rule val ui = createComposeRule()

    @Test
    fun onlyAnExplicitTapWithFreshAccessCopiesTextAndMarksItSensitive() {
        val context = ApplicationProvider.getApplicationContext<Application>()
        val clipboard = requireNotNull(context.getSystemService(ClipboardManager::class.java))
        clipboard.clearPrimaryClip()
        val text = "Private waiting message"
        val disk = object : AssistantFollowUpStorage {
            override suspend fun load() = FollowUpQueue(listOf(FollowUp("held", text)))
            override suspend fun clear() = Unit
            override suspend fun save(queue: FollowUpQueue) = false
        }
        val list = AssistantFollowUps(disk) { true }
        runBlocking {
            list.load()
            list.moveToDraft(list.items.single()) { false }
        }
        var online by mutableStateOf(false)
        var allowed = false
        val copy = context.getString(R.string.assistant_follow_up_copy)
        ui.setContent {
            MaterialTheme {
                Column {
                    if (online) AssistantQueueWarning(list) { allowed } else AssistantQueueAccessNote()
                }
            }
        }
        ui.onNodeWithText(context.getString(R.string.assistant_follow_up_access_pending)).assertIsDisplayed()
        ui.onNodeWithText(copy).assertDoesNotExist()
        ui.onNodeWithText(text).assertDoesNotExist()
        ui.runOnIdle { online = true }
        ui.onNodeWithText(copy).assertIsDisplayed().performClick()
        ui.runOnIdle {
            assertNull(clipboard.primaryClip)
            allowed = true
        }
        ui.onNodeWithText(copy).performClick()
        ui.runOnIdle {
            val clip = requireNotNull(clipboard.primaryClip)
            assertEquals(text, clip.getItemAt(0).text.toString())
            assertNotEquals(text, clip.description.label.toString())
            assertTrue(clip.description.extras?.getBoolean("android.content.extra.IS_SENSITIVE") == true)
        }
        ui.onNodeWithText(context.getString(R.string.assistant_follow_up_discard_copy)).performClick()
        ui.onNodeWithText(copy).assertDoesNotExist()
    }
}
