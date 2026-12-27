package dev.harw.mobile

import android.app.Application
import android.content.ClipboardManager
import android.content.Context
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.assertIsNotEnabled
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onNodeWithContentDescription
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(application = Application::class, sdk = [35], qualifiers = "en-w412dp-h892dp-mdpi")
class AssistantCompactComposerTest {
    @get:Rule val ui = createComposeRule()
    private fun label(id: Int) = RuntimeEnvironment.getApplication().getString(id)

    @Test
    fun encryptedRoomKeepsTheModelVisibleWhileItsRealActionsFoldIntoThePlusMenu() {
        val id = requireNotNull(UiaRoomId.parse("uia-local-v1:0123456789abcdef0123456789abcdef"))
        val snapshot = requireNotNull(UiaRoomSnapshot.fromCore(UiaRoomUnlockLease(id), 0L, emptyList()))
        var modelEnabled by mutableStateOf(false)
        var models = 0
        var library = 0
        var sends = 0
        ui.setContent {
            MaterialTheme {
                Surface(Modifier.fillMaxSize()) {
                    UiaRoomPanel(
                        state = UiaRoomState.Open(snapshot, UiaRoomWork.Idle),
                        onRequestUnlock = {}, onRetryOpen = {},
                        onSubmit = { sends++; false }, onRequestCancel = { false }, onDismissIssue = { _, _ -> },
                        tools = PrivateRoomTools(
                            model = "Pinned model", modelEnabled = modelEnabled,
                            onModel = { models++ }, onLibrary = { library++ }, workOpen = false, onWork = null,
                            inComposer = true,
                        ),
                    )
                }
            }
        }
        val shownModel = RuntimeEnvironment.getApplication().getString(R.string.assistant_compact_model, "Pinned model")
        ui.onNodeWithText(shownModel).assertIsDisplayed()
        ui.onNodeWithText(label(R.string.local_uia_room_library)).assertDoesNotExist()
        ui.onNodeWithContentDescription(label(R.string.chat_tools_open)).performClick()
        ui.onNodeWithText(label(R.string.cloud_screen_model_title)).assertIsNotEnabled()
        ui.onNodeWithText(label(R.string.local_uia_room_library)).performClick()
        assertEquals(1, library)
        assertEquals(0, models)
        assertEquals(0, sends)
        ui.onNodeWithContentDescription(label(R.string.chat_tools_open)).assertIsDisplayed()
        ui.runOnIdle { modelEnabled = true }
        ui.onNodeWithContentDescription(label(R.string.chat_tools_open)).performClick()
        ui.onNodeWithText(label(R.string.cloud_screen_model_title)).performClick()
        assertEquals(1, models)
        assertEquals(0, sends)
    }

    @Test
    fun encryptedAnswersUseMarkdownWhileOwnerWordingStaysPlain() {
        val id = requireNotNull(UiaRoomId.parse("uia-local-v1:0123456789abcdef0123456789abcdef"))
        val snapshot = requireNotNull(UiaRoomSnapshot.fromCore(
            UiaRoomUnlockLease(id), 1L,
            listOf(UiaCommittedPair("# Owner wording", "# Answer heading\n\n- A useful detail")),
        ))
        ui.setContent {
            MaterialTheme {
                Surface(Modifier.fillMaxSize()) {
                    UiaRoomPanel(
                        state = UiaRoomState.Open(snapshot, UiaRoomWork.Idle),
                        onRequestUnlock = {}, onRetryOpen = {}, onSubmit = { false },
                        onRequestCancel = { false }, onDismissIssue = { _, _ -> },
                    )
                }
            }
        }
        ui.onNodeWithText("# Owner wording").assertIsDisplayed()
        ui.onNodeWithText("Answer heading").assertIsDisplayed()
        ui.onNodeWithText("# Answer heading\n\n- A useful detail").assertDoesNotExist()
        ui.onNodeWithText("A useful detail").assertIsDisplayed()
    }

    @Test
    fun cloudSummaryUsesTheExistingMarkdownRendererAndMarksCopiedCodeSensitive() {
        ui.setContent {
            MaterialTheme {
                Surface(Modifier.fillMaxSize()) {
                    Column { CloudSummaryTurn("# Summary heading\n\n```text\nprivate example\n```") }
                }
            }
        }
        ui.onNodeWithText("Summary heading").assertIsDisplayed()
        ui.onNodeWithText("Kopieren").performClick()
        val app = RuntimeEnvironment.getApplication()
        val clipboard = app.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        assertTrue(clipboard.primaryClipDescription?.extras?.getBoolean("android.content.extra.IS_SENSITIVE") == true)
        assertEquals("private example", clipboard.primaryClip?.getItemAt(0)?.text?.toString()?.trim())
    }
}
