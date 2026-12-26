package dev.harw.mobile

import android.app.Application
import android.content.res.Configuration
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.MaterialTheme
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
import androidx.compose.ui.test.hasSetTextAction
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onNode
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.onRoot
import androidx.compose.ui.test.performClick
import androidx.compose.ui.unit.Density
import androidx.compose.ui.unit.dp
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(application = Application::class, sdk = [35], qualifiers = "de-w320dp-h480dp-mdpi")
class PersonalUiaQueueLayoutTest {
    @get:Rule val ui = createComposeRule()

    @Test
    fun queueAndStoppedNoticeLeaveEditorAndStopReachableAtLargeFontSize() {
        var stopped = false
        ui.setContent {
            val config = Configuration(LocalConfiguration.current).apply { fontScale = 1.5f }
            val density = Density(LocalDensity.current.density, 1.5f)
            CompositionLocalProvider(LocalConfiguration provides config, LocalDensity provides density) {
                MaterialTheme {
                    Surface(Modifier.fillMaxSize()) {
                        Column(Modifier.fillMaxSize().padding(horizontal = 12.dp)) {
                            PersonalUiaFollowUpTray(
                                notice = { AssistantStoppedNotice("A stopped answer", true, {}, {}) },
                                queue = {
                                    AssistantFollowUpList(
                                        items = List(12) { FollowUp("$it", "Queued message number $it") },
                                        reasons = emptyMap(), edit = null, onEdit = {}, accepts = { true },
                                        onSave = { _, _ -> true }, onRemove = {}, onResume = {},
                                        onUseAsNew = {}, canUseAsNew = true, onCheck = {}, canCheck = false,
                                    )
                                },
                            )
                            var draft by remember { mutableStateOf("A follow-up") }
                            PersonalUiaFollowUpComposer(
                                draft, { draft = it }, "Nachricht", "Zur Warteschlange hinzufügen",
                                "Maximal 4 KiB", true, {}, AssistantStop("turn"), true, { stopped = true },
                            )
                        }
                    }
                }
            }
        }
        val input = ui.onNode(hasSetTextAction()).assertIsDisplayed().fetchSemanticsNode().boundsInRoot
        val stopLabel = androidx.test.core.app.ApplicationProvider.getApplicationContext<Application>()
            .getString(R.string.assistant_follow_up_stop)
        val stop = ui.onNodeWithText(stopLabel).assertIsDisplayed()
        val stopBounds = stop.fetchSemanticsNode().boundsInRoot
        val frame = ui.onRoot().fetchSemanticsNode().boundsInRoot
        assertTrue(input.bottom <= stopBounds.top && stopBounds.bottom <= frame.bottom)
        stop.performClick()
        assertTrue(stopped)
    }
}
