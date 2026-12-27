package dev.harw.mobile

import android.app.Application
import android.content.res.Configuration
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.Surface
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.assertIsEnabled
import androidx.compose.ui.test.assertIsNotEnabled
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onNodeWithContentDescription
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performTextInput
import androidx.compose.ui.test.performTextReplacement
import androidx.compose.ui.unit.Density
import androidx.compose.ui.unit.dp
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import uniffi.harw_mobile_ffi.MobileAssistantSessionMessage
import uniffi.harw_mobile_ffi.MobilePersonalUiaMessageRole
import uniffi.harw_mobile_ffi.MobilePersonalUiaTranscriptMessage

@RunWith(RobolectricTestRunner::class)
@Config(application = Application::class, sdk = [35], qualifiers = "de-w320dp-h720dp-mdpi")
class PersonalUiaSessionsLayoutTest {
    @get:Rule val ui = createComposeRule()

    private fun label(id: Int) = RuntimeEnvironment.getApplication().getString(id)

    @Test fun sessionMessagesRemainPlainAndPlaceTheUserOnTheRight() {
        ui.setContent {
            val config = Configuration(LocalConfiguration.current).apply { fontScale = 1.5f }
            val density = Density(LocalDensity.current.density, 1.5f)
            CompositionLocalProvider(LocalConfiguration provides config, LocalDensity provides density) {
                HarwTheme(true) {
                    Surface(Modifier.fillMaxSize()) {
                        Column(Modifier.padding(12.dp)) {
                            SessionsMessage(MobileAssistantSessionMessage(true, "A short question", null, false))
                            SessionsMessage(MobileAssistantSessionMessage(false, "**Plain reply**", null, true))
                            OfflineCopyMessage("Assistant", MobilePersonalUiaTranscriptMessage(
                                MobilePersonalUiaMessageRole.ASSISTANT, "Offline reply", true, true, null,
                            ))
                        }
                    }
                }
            }
        }
        val user = ui.onNodeWithText("A short question", useUnmergedTree = true)
            .assertIsDisplayed().fetchSemanticsNode().boundsInRoot
        val reply = ui.onNodeWithText("**Plain reply**", useUnmergedTree = true)
            .assertIsDisplayed().fetchSemanticsNode().boundsInRoot
        assertTrue(user.left > reply.left && user.bottom <= reply.top)
        ui.onNodeWithText("Offline reply", useUnmergedTree = true).assertIsDisplayed()
        ui.onNodeWithText(label(R.string.personal_uia_history_outreach), useUnmergedTree = true).assertIsDisplayed()
        ui.onNodeWithText(label(R.string.personal_uia_history_excerpt), useUnmergedTree = true).assertIsDisplayed()
    }

    @Test fun instructionArrowOnlyOpensReviewForValidEnabledText() {
        var reviewed = ""
        var allowed by mutableStateOf(true)
        ui.setContent {
            HarwTheme(true) {
                var text by remember { mutableStateOf("") }
                SessionsInstructionInput(text, allowed, { text = it }, { reviewed = it })
            }
        }
        val editor = ui.onNodeWithContentDescription(label(R.string.uia_sessions_instruction))
        val review = ui.onNodeWithContentDescription(label(R.string.uia_sessions_review))
        review.assertIsNotEnabled()
        editor.performTextInput("Please check this")
        review.assertIsEnabled().performClick()
        assertEquals("Please check this", reviewed)
        ui.runOnIdle { allowed = false }
        review.assertIsNotEnabled()
        ui.runOnIdle { allowed = true }
        editor.performTextReplacement("bad\u202etext")
        review.assertIsNotEnabled()
        ui.onNodeWithText(label(R.string.uia_sessions_instruction_invalid)).assertIsDisplayed()
        assertEquals("Please check this", reviewed)
    }
}
