package dev.harw.mobile

import android.app.Application
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.mutableStateOf
import androidx.compose.ui.semantics.SemanticsActions
import androidx.compose.ui.test.SemanticsMatcher
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.assertIsNotDisplayed
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.longClick
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performSemanticsAction
import androidx.compose.ui.test.performTouchInput
import androidx.test.core.app.ApplicationProvider
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import uniffi.harw_mobile_ffi.TranscriptKind

@RunWith(RobolectricTestRunner::class)
@Config(application = Application::class, sdk = [35], qualifiers = "en-w360dp-h720dp-mdpi")
class ConversationToolsLayoutTest {
    @get:Rule val compose = createComposeRule()

    private fun label(id: Int) = ApplicationProvider.getApplicationContext<Application>().getString(id)

    @Test
    fun foldedToolsHideControlsWithoutEndingTheVisit() {
        val expanded = mutableStateOf(false)
        var mounted = 0
        var disposed = 0
        compose.setContent {
            MaterialTheme {
                PersonalUiaConversationTools(expanded.value, { expanded.value = !expanded.value }) {
                    DisposableEffect(Unit) {
                        mounted++
                        onDispose { disposed++ }
                    }
                    Text("Inbox fixture")
                }
            }
        }
        val tools = compose.onNodeWithText(label(R.string.conversation_optional_tools))
        val body = compose.onNodeWithText("Inbox fixture")
        body.assertIsNotDisplayed()
        tools.performClick()
        body.assertIsDisplayed()
        tools.performClick()
        body.assertIsNotDisplayed()
        compose.runOnIdle {
            assertEquals(1, mounted)
            assertEquals(0, disposed)
        }
    }

    @Test
    fun longPressAndAccessibilityOpenTheSamePermissionBoundActions() {
        val canFork = mutableStateOf(true)
        var forked = 0
        compose.setContent {
            MaterialTheme {
                MessageBlock(
                    "Assistant fixture", "Body", TranscriptKind.ASSISTANT,
                    onFork = if (canFork.value) ({ forked++ }) else null,
                )
            }
        }
        val fork = compose.onNodeWithText(label(R.string.live_chat_fork))
        fork.assertDoesNotExist()
        compose.onNodeWithText("Assistant fixture").performTouchInput { longClick() }
        fork.assertIsDisplayed().performClick()
        compose.runOnIdle { assertEquals(1, forked) }

        val actions = compose.onNode(SemanticsMatcher.keyIsDefined(SemanticsActions.CustomActions))
        actions.performSemanticsAction(SemanticsActions.CustomActions) { offered ->
            val menu = offered.single { it.label == label(R.string.conversation_message_actions) }
            assertTrue(menu.action())
        }
        fork.assertIsDisplayed()
        compose.runOnIdle { canFork.value = false }
        fork.assertDoesNotExist()
        actions.assertDoesNotExist()
        compose.runOnIdle { assertEquals(1, forked) }
    }
}
