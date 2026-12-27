package dev.harw.mobile

import android.app.Application
import android.graphics.Bitmap
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.ArrowBack
import androidx.compose.material.icons.outlined.Keyboard
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.asAndroidBitmap
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.SemanticsActions
import androidx.compose.ui.semantics.SemanticsProperties
import androidx.compose.ui.test.SemanticsMatcher
import androidx.compose.ui.test.assert
import androidx.compose.ui.test.assertHasNoClickAction
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.assertIsNotEnabled
import androidx.compose.ui.test.captureToImage
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.longClick
import androidx.compose.ui.test.onNodeWithContentDescription
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.onRoot
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performScrollTo
import androidx.compose.ui.test.performTouchInput
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import java.io.File
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import uniffi.harw_mobile_ffi.MobileTerminalProfile
import uniffi.harw_mobile_ffi.ServerProfile

@RunWith(RobolectricTestRunner::class)
@Config(application = Application::class, sdk = [35], qualifiers = "en-w412dp-h892dp-mdpi")
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class RemoteTerminalTabLayoutTest {
    @get:Rule val ui = createComposeRule()

    private fun label(id: Int) = org.robolectric.RuntimeEnvironment.getApplication().getString(id)

    private fun capture(file: String) {
        val folder = System.getenv("HARW_UI_PREVIEWS")?.let(::File) ?: return
        val bitmap = ui.onRoot().captureToImage().asAndroidBitmap()
        check(folder.isDirectory || folder.mkdirs())
        File(folder, "$file.png").outputStream().use { check(bitmap.compress(Bitmap.CompressFormat.PNG, 100, it)) }
    }

    @Test
    @Config(qualifiers = "de-w320dp-h720dp-mdpi")
    fun connectingProfileNamesItsTargetOnNarrowScreens() {
        var opening by mutableStateOf(false)
        val profile = MobileTerminalProfile("owner-root", "root")
        ui.setContent {
            HarwTheme(dark = true) {
                Surface(Modifier.fillMaxSize()) {
                    Column {
                        HarwHeader(stringResource(R.string.remote_terminal_title), onBack = {}) {}
                        Column(
                            Modifier.fillMaxWidth().padding(pageInset),
                            verticalArrangement = Arrangement.spacedBy(14.dp),
                        ) {
                            TerminalTabStrip(Modifier.fillMaxWidth(), true, false, null, {}, {}) {}
                            Text(stringResource(R.string.shell_source), style = MaterialTheme.typography.titleMedium)
                            Text("Harw Tor · gateway-mobile")
                            HorizontalDivider()
                            Text(stringResource(R.string.shell_profiles), style = MaterialTheme.typography.titleMedium)
                            TerminalProfileButton(profile, enabled = !opening, connecting = opening) { opening = true }
                        }
                    }
                }
            }
        }
        val ready = ui.onNodeWithText("owner-root · root")
        val before = ready.fetchSemanticsNode().boundsInRoot
        ready.performClick()
        val state = ui.onNodeWithText(label(R.string.terminal_tab_connecting) + " · owner-root · root")
        state.assertIsDisplayed().assertHasNoClickAction()
        state.assert(SemanticsMatcher.expectValue(SemanticsProperties.LiveRegion, LiveRegionMode.Polite))
        val after = state.fetchSemanticsNode().boundsInRoot
        assertEquals(before.top, after.top, 1f)
        assertEquals(before.left, after.left, 1f)
        assertEquals(before.right, after.right, 1f)
        assertTrue(after.right < ui.onRoot().fetchSemanticsNode().boundsInRoot.right)
        capture("remote-terminal-connecting")
    }

    @Test
    @Config(qualifiers = "de-w320dp-h720dp-mdpi")
    fun newTabKeepsConnectingOnTheChosenHostThenOnTheChosenProfile() {
        val pins = listOf("first", "second").map { node ->
            ServerProfile(
                version = 1U, label = "Harw Tor", endpoint = "", serverNodeId = node,
                serverPublicKeyHex = "01", onion = "$node.onion:443",
            )
        }
        val launch = RemoteTerminalVisit.Launch(null)
        val connecting = label(R.string.terminal_tab_connecting)
        ui.setContent {
            HarwTheme(dark = true) {
                Column(Modifier.fillMaxWidth().padding(pageInset), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    TerminalLaunchChoices(
                        launch, pins, choosingHost = launch.pin == null,
                        onHost = { launch.selectHost(it, fromPicker = true) },
                        onProfile = launch::selectProfile,
                    )
                }
            }
        }
        ui.onNodeWithText("Harw Tor · second").performClick()
        ui.onNodeWithText("$connecting · Harw Tor · second").assertIsDisplayed().assertHasNoClickAction()
        ui.onNodeWithText("Harw Tor · first").assertIsNotEnabled()
        ui.runOnIdle {
            assertTrue(launch.pin === pins.last() && launch.detail)
            launch.profiles = listOf(MobileTerminalProfile("shell", "operator"), MobileTerminalProfile("owner-root", "root"))
        }
        ui.onNodeWithText("shell · operator").performClick()
        ui.onNodeWithText("$connecting · shell · operator").assertIsDisplayed().assertHasNoClickAction()
        ui.onNodeWithText("owner-root · root").assertIsNotEnabled()
        ui.runOnIdle {
            launch.selectProfile(launch.profiles.last())
            assertTrue(launch.profile === launch.profiles.first())
            assertTrue(launch.claimStart())
            assertTrue(!launch.claimStart())
        }
    }

    @Test
    @Config(qualifiers = "de-w412dp-h892dp-mdpi")
    fun tabMenuOnlyOffersActionsForTheChosenTab() {
        var active by mutableStateOf(false)
        val actions = mutableListOf<TerminalMenuAction>()
        ui.setContent {
            HarwTheme(dark = true) {
                Surface(Modifier.fillMaxSize()) {
                    TerminalTabMenuBody(
                        title = "1 · root · gateway-mobile",
                        target = RemoteTerminalVisit.TerminalTarget(
                            "gateway-mobile", "root", "owner-root", "00000001", "test", 1uL,
                        ),
                        attached = active, copyAllowed = active, filesAvailable = true,
                        onClose = {}, onAction = { actions += it },
                    ) {
                        Text("root@gateway-mobile · 80 × 24")
                        Text(stringResource(R.string.terminal_tab_folder, "/home"))
                    }
                }
            }
        }
        fun item(action: TerminalMenuAction) = ui.onNodeWithText(label(action.title))
        item(TerminalMenuAction.Keyboard).assertDoesNotExist()
        item(TerminalMenuAction.Copy).assertDoesNotExist()
        item(TerminalMenuAction.Detach).assertDoesNotExist()
        item(TerminalMenuAction.Files).performClick()
        item(TerminalMenuAction.Duplicate).performClick()
        assertEquals(listOf(TerminalMenuAction.Files, TerminalMenuAction.Duplicate), actions)
        ui.runOnIdle { active = true }
        item(TerminalMenuAction.Keyboard).assertIsDisplayed()
        item(TerminalMenuAction.Copy).assertIsDisplayed()
        item(TerminalMenuAction.Detach).assertIsDisplayed()
        val disconnect = item(TerminalMenuAction.Disconnect).fetchSemanticsNode().boundsInRoot
        val end = item(TerminalMenuAction.End).fetchSemanticsNode().boundsInRoot
        assertTrue(end.top > disconnect.bottom)
        capture("remote-terminal-menu")
        item(TerminalMenuAction.Copy).performClick()
        assertEquals(TerminalMenuAction.Copy, actions.last())
        assertTrue(TerminalMenuAction.End !in actions)
    }

    private fun renderNarrowTabs(
        labels: List<String>, effects: MutableList<String>, active: () -> Int = { 0 }, select: (Int) -> Unit = {},
    ) {
        ui.setContent {
            HarwTheme(dark = true) {
                Row(
                    Modifier.fillMaxWidth().padding(horizontal = 6.dp),
                    horizontalArrangement = Arrangement.spacedBy(4.dp),
                ) {
                    TerminalControl("", description = "Back", icon = Icons.AutoMirrored.Outlined.ArrowBack) {}
                    TerminalTabStrip(
                        Modifier.weight(1f), false, false, null, { effects += "sources" }, { effects += "new" },
                    ) { width ->
                        labels.forEachIndexed { index, name ->
                            TerminalTabChip(
                                label = name, selected = active() == index, ending = false, tabWidth = width,
                                menuLabel = stringResource(R.string.terminal_tab_menu),
                                selectedLabel = stringResource(
                                    if (active() == index) R.string.shell_selected else R.string.shell_unselected,
                                ),
                                onClick = { select(index) }, onEnd = { effects += "end" },
                                onMenu = { effects += "menu-$index" },
                            )
                        }
                    }
                    TerminalControl("", description = "Keyboard", icon = Icons.Outlined.Keyboard) {}
                }
            }
        }
    }

    @Test
    @Config(qualifiers = "de-w320dp-h720dp-mdpi")
    fun narrowSingleTabKeepsBothNeighboringButtonsAndItsMenuReachable() {
        val effects = mutableListOf<String>()
        val name = "1 · root · gateway-mobile"
        renderNarrowTabs(listOf(name), effects)
        val sources = ui.onNodeWithContentDescription(label(R.string.remote_terminal_sources))
        val add = ui.onNodeWithContentDescription(label(R.string.terminal_tab_new))
        val tab = ui.onNodeWithText(name)
        val bounds = tab.fetchSemanticsNode().boundsInRoot
        assertTrue(sources.fetchSemanticsNode().boundsInRoot.width >= 47f)
        assertTrue(add.fetchSemanticsNode().boundsInRoot.width >= 47f)
        assertTrue(bounds.left >= sources.fetchSemanticsNode().boundsInRoot.right)
        assertTrue(bounds.right <= add.fetchSemanticsNode().boundsInRoot.left)
        ui.onNodeWithContentDescription(label(R.string.shell_end)).assertDoesNotExist()
        tab.performTouchInput { longClick() }
        add.performClick()
        assertEquals(listOf("menu-0", "new"), effects)
    }

    @Test
    @Config(qualifiers = "de-w320dp-h720dp-mdpi")
    fun fourLongTabsScrollWithoutTakingSourcesAndNewOffScreen() {
        val effects = mutableListOf<String>()
        val labels = (1..4).map { "$it · gateway-mobile-long-name" }
        var active by mutableIntStateOf(0)
        renderNarrowTabs(labels, effects, { active }) { active = it }
        val sources = ui.onNodeWithContentDescription(label(R.string.remote_terminal_sources))
        val add = ui.onNodeWithContentDescription(label(R.string.terminal_tab_new))
        val left = sources.assertIsDisplayed().fetchSemanticsNode().boundsInRoot
        val right = add.assertIsDisplayed().fetchSemanticsNode().boundsInRoot
        val last = ui.onNodeWithText(labels.last())
        last.performScrollTo().performTouchInput { longClick() }
        assertEquals(0, active)
        last.performClick()
        assertEquals(labels.lastIndex, active)
        assertEquals(left, sources.assertIsDisplayed().fetchSemanticsNode().boundsInRoot)
        assertEquals(right, add.assertIsDisplayed().fetchSemanticsNode().boundsInRoot)
        val tab = last.assertIsDisplayed().fetchSemanticsNode().boundsInRoot
        assertTrue(left.right <= tab.left && tab.right <= right.left)
        sources.performClick()
        add.performClick()
        assertEquals(listOf("menu-3", "sources", "new"), effects)
    }

    @Test
    @Config(qualifiers = "de-w256dp-h720dp-mdpi")
    fun splitWindowStillScrollsToBothControlsAndEveryTab() {
        val effects = mutableListOf<String>()
        val labels = listOf("1 · gateway-mobile", "2 · gateway-secondary")
        renderNarrowTabs(labels, effects)
        ui.onNodeWithContentDescription(label(R.string.terminal_tab_new)).performScrollTo().performClick()
        ui.onNodeWithText(labels.last()).performScrollTo().performTouchInput { longClick() }
        ui.onNodeWithText(labels.first()).performScrollTo().performTouchInput { longClick() }
        ui.onNodeWithContentDescription(label(R.string.remote_terminal_sources)).performScrollTo().performClick()
        assertEquals(listOf("new", "menu-1", "menu-0", "sources"), effects)
    }

    @Test
    fun tabsAreCompactAndLongPressOpensOnlyTheirMenu() {
        val effects = mutableListOf<String>()
        var selected by mutableIntStateOf(1)
        var multiple by mutableStateOf(false)
        val labels = listOf("1 · root · gateway-mobile", "2 · gateway-worker-long-name")
        ui.setContent {
            HarwTheme(dark = true) {
                Surface(Modifier.fillMaxSize(), color = TerminalBackground) {
                    Column(Modifier.fillMaxSize()) {
                        Row(
                            Modifier.fillMaxWidth().padding(horizontal = 6.dp, vertical = 3.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(4.dp),
                        ) {
                            TerminalControl("", description = "Back", icon = Icons.AutoMirrored.Outlined.ArrowBack) {}
                            TerminalTabStrip(
                                Modifier.weight(1f), false, false, null, { effects += "sources" }, { multiple = true },
                            ) { width ->
                                for (index in 1..(if (multiple) 2 else 1)) {
                                    val active = selected == index
                                    TerminalTabChip(
                                        label = labels[index - 1], selected = active, ending = false, tabWidth = width,
                                        menuLabel = stringResource(R.string.terminal_tab_menu),
                                        selectedLabel = stringResource(if (active) R.string.shell_selected else R.string.shell_unselected),
                                        onClick = { if (!active) { selected = index; effects += "focus-$index" } },
                                        onEnd = { effects += "end-$index" }, onMenu = { effects += "menu-$index" },
                                    )
                                }
                            }
                            TerminalControl("", description = "Show keyboard", icon = Icons.Outlined.Keyboard) {}
                        }
                        TerminalWriterLine(
                            RemoteTerminalVisit.TerminalTarget("gateway-mobile", "root", "owner-root", "00000001", "test", 1uL),
                            0uL, Modifier.fillMaxWidth().height(24.dp),
                        )
                        Text(
                            "➜  ~  ▌", Modifier.padding(horizontal = 12.dp), color = TerminalForeground,
                            fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodyMedium,
                        )
                    }
                }
            }
        }
        ui.onNodeWithText(labels[0]).assertIsDisplayed()
        val add = ui.onNodeWithContentDescription(label(R.string.terminal_tab_new)).assertIsDisplayed()
        val back = ui.onNodeWithContentDescription("Back").fetchSemanticsNode().boundsInRoot
        val keyboard = ui.onNodeWithContentDescription("Show keyboard").fetchSemanticsNode().boundsInRoot
        assertTrue(back.height in 39f..42f && keyboard.left > back.right)
        capture("remote-terminal-tabs")
        add.performClick()
        val second = ui.onNodeWithText(labels[1])
        second.assert(SemanticsMatcher.keyIsDefined(SemanticsActions.OnLongClick))
        second.performScrollTo().performTouchInput { longClick() }
        assertEquals(listOf("menu-2"), effects)
        assertEquals(1, selected)
        second.performClick()
        second.performClick()
        second.performScrollTo().performTouchInput { longClick() }
        assertEquals(listOf("menu-2", "focus-2", "menu-2"), effects)
        assertEquals(2, selected)
        assertEquals(keyboard, ui.onNodeWithContentDescription("Show keyboard").fetchSemanticsNode().boundsInRoot)
        ui.onNodeWithContentDescription(label(R.string.shell_end)).performClick()
        assertEquals("end-2", effects.last())
    }
}
