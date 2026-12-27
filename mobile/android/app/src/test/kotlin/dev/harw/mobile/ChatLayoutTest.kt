package dev.harw.mobile

import android.app.Application
import android.content.res.Configuration
import android.graphics.Bitmap
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Bookmarks
import androidx.compose.material.icons.outlined.EventNote
import androidx.compose.material.icons.outlined.FolderOpen
import androidx.compose.material.icons.outlined.PersonOutline
import androidx.compose.material.icons.outlined.Settings
import androidx.compose.material.icons.outlined.Timer
import androidx.compose.material.icons.outlined.Tune
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.asAndroidBitmap
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.SemanticsActions
import androidx.compose.ui.test.SemanticsMatcher
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.assertIsEnabled
import androidx.compose.ui.test.assertIsNotEnabled
import androidx.compose.ui.test.captureToImage
import androidx.compose.ui.test.hasContentDescription
import androidx.compose.ui.test.hasAnyDescendant
import androidx.compose.ui.test.hasSetTextAction
import androidx.compose.ui.test.hasText
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onAllNodesWithContentDescription
import androidx.compose.ui.test.onAllNodesWithText
import androidx.compose.ui.test.onNodeWithContentDescription
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.onRoot
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performScrollTo
import androidx.compose.ui.test.performSemanticsAction
import androidx.compose.ui.test.performTextInput
import androidx.compose.ui.unit.Density
import androidx.compose.ui.unit.dp
import java.io.File
import kotlinx.coroutines.CompletableDeferred
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.MobileDeviceMemorySelector
import uniffi.harw_mobile_ffi.MobileMemoryAccess
import uniffi.harw_mobile_ffi.MobileMemorySource
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerCommand as OwnerCommand
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerResult as OwnerResult
import uniffi.harw_mobile_ffi.MobileTemporaryChatDestination
import uniffi.harw_mobile_ffi.MobileTemporaryChatReply
import uniffi.harw_mobile_ffi.TemporaryChatInterface
import uniffi.harw_mobile_ffi.TemporaryChatObserver
import uniffi.harw_mobile_ffi.TranscriptKind
import uniffi.harw_mobile_ffi.UiaModelChoice

/** Renders production composables with invented examples. Never starts the application, a model or a network. */
@RunWith(RobolectricTestRunner::class)
@Config(application = Application::class, sdk = [35], qualifiers = "en-w412dp-h892dp-mdpi")
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class ChatLayoutTest {
    @get:Rule val ui = createComposeRule()

    private fun label(id: Int) = RuntimeEnvironment.getApplication().getString(id)
    private fun button(id: Int) = ui.onNodeWithContentDescription(label(id))
    private fun text(id: Int) = ui.onNodeWithText(label(id))

    private fun render(scale: Float = 1f, dark: Boolean = true, body: @Composable () -> Unit) {
        ui.setContent {
            val configuration = Configuration(LocalConfiguration.current).apply { fontScale = scale }
            val density = Density(LocalDensity.current.density, scale)
            CompositionLocalProvider(LocalConfiguration provides configuration, LocalDensity provides density) {
                HarwTheme(dark) { Surface(Modifier.fillMaxSize(), content = body) }
            }
        }
        ui.waitForIdle()
    }

    private fun capture(file: String) {
        val folder = System.getenv("HARW_UI_PREVIEWS")?.let(::File) ?: return
        val bitmap = ui.onRoot().captureToImage().asAndroidBitmap()
        check(folder.isDirectory || folder.mkdirs())
        File(folder, "$file.png").outputStream().use { check(bitmap.compress(Bitmap.CompressFormat.PNG, 100, it)) }
    }

    @Test
    fun agentStartDoesNotRenderThePreviousChatsDeviceWarningDuringLookup() {
        var visit by mutableIntStateOf(0)
        val pending = CompletableDeferred<Boolean>()
        val frames = mutableListOf<Pair<Int, Boolean?>>()
        render {
            val step = visit
            val device = rememberRunsOnDevice(step != 2, if (step == 0) "first" else "next", 0) { _, session ->
                if (session == "first") true else pending.await()
            }
            SideEffect { frames += step to device }
        }
        ui.runOnIdle {
            assertEquals(0 to true, frames.last())
            visit = 1
        }
        ui.runOnIdle {
            assertEquals(1 to null, frames.last())
            assertTrue(frames.none { (step, value) -> step == 1 && value != null })
            pending.complete(true)
        }
        ui.runOnIdle {
            assertEquals(1 to true, frames.last())
            visit = 2
        }
        ui.runOnIdle {
            assertEquals(2 to false, frames.last())
            assertTrue(frames.none { (step, value) -> step == 2 && value != false })
        }
    }

    @Test
    fun aNewRevisionClosesTheProviderDialogEvenWhenTheChoiceLooksIdentical() {
        val choice = UiaModelChoice(
            selection = "provider/a", onDevice = false, providerName = "Provider",
            destination = "binding", approved = false, effort = null,
        )
        val review = RuntimeEnvironment.getApplication().getString(R.string.local_uia_room_review_saved, choice.selection)
        var revision by mutableStateOf(1L)
        var approved = 0
        render {
            Column { StoredRoomApproval("assistant", choice, true, revision) { approved++ } }
        }
        ui.onNodeWithText(review).performClick()
        text(R.string.local_uia_room_provider_confirm_title).assertIsDisplayed()
        ui.runOnIdle { revision++ }
        text(R.string.local_uia_room_provider_confirm_title).assertDoesNotExist()
        assertEquals(0, approved)
        ui.onNodeWithText(review).performClick()
        text(R.string.local_uia_room_provider_confirm).performClick()
        assertEquals(1, approved)
    }

    @Test
    fun reopenedCloudMemoryCanReadWaitingSuggestionsWithoutStartingAnotherRun() {
        val access = MobileMemoryAccess(
            view = true, save = true, forget = false, select = false, revoke = false,
            share = true, settings = false, release = false, rescan = true,
        )
        val source = MobileMemorySource(
            space = "Personal", project = false, shared = false, online = true,
            writable = true, readPosition = null, selectedWrite = true,
        )
        var requests = 0
        val actions = OwnerActions(
            canChange = false, canReviewWaitingMemories = true,
            load = { error("Unexpected call: $it") }, changed = {},
            review = { _, _ -> error("Unexpected write") },
            waitingMemories = { requests++ },
        )
        render {
            Column(Modifier.fillMaxWidth().verticalScroll(rememberScrollState()).padding(pageInset)) {
                MemorySources(OwnerResult.Sources(false, access, 1uL, listOf(source)), actions)
            }
        }
        text(R.string.memory_rescan_cloud_title).assertIsNotEnabled()
        assertEquals(0, requests)
        text(R.string.memory_rescan_cloud_review).performScrollTo().performClick()
        assertEquals(1, requests)
    }

    @Test
    fun cloudPermissionIsExplicitAndAStatusCheckCannotStartAnotherReview() {
        val commands = mutableListOf<OwnerCommand>()
        var consent: String? = null
        var waitingOpened = false
        val actions = OwnerActions(
            canChange = true, canReviewWaitingMemories = true, memoryServer = "coordinator-alpha",
            load = { commands += it }, changed = {},
            review = { command, summary ->
                assertEquals(OwnerCommand.RescanMemory, command)
                consent = summary
            },
            waitingMemories = { waitingOpened = true },
        )
        val preview = OwnerResult.MemoryRescanPreview("Personal", "demo", "compact", "https://example.test")
        var step by mutableIntStateOf(0)
        render {
            Column {
                HarwHeader(stringResource(R.string.memory_rescan_cloud_title), onBack = {}) {}
                Column(
                    Modifier.fillMaxWidth().verticalScroll(rememberScrollState()).padding(pageInset),
                    verticalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    when (step) {
                        0 -> CloudMemoryRescanPreview(preview, actions)
                        1 -> CloudMemoryRescanPending(actions)
                        else -> CloudMemoryRescanResult(OwnerResult.MemoryRescanned(10u, 3u, 2u, 1u, true), actions)
                    }
                }
            }
        }
        assertTrue(commands.isEmpty() && consent == null && !waitingOpened)
        capture("cloud-memory")
        text(R.string.memory_rescan_cloud_confirm).performScrollTo().performClick()
        val summary = requireNotNull(consent)
        for (detail in listOf("Personal", "demo", "compact", "https://example.test", "coordinator-alpha", "24")) {
            assertTrue(summary.contains(detail))
        }
        assertTrue(commands.isEmpty())
        ui.runOnIdle { step = 1 }
        text(R.string.memory_rescan_cloud_status).performClick()
        assertEquals(listOf(OwnerCommand.MemoryRescanStatus), commands)
        ui.runOnIdle { step = 2 }
        text(R.string.memory_rescan_cloud_limited).assertIsDisplayed()
        assertTrue(!waitingOpened)
        text(R.string.memory_rescan_cloud_review).performClick()
        assertTrue(waitingOpened)
    }

    @Test
    fun memoryPreviewNamesTheRecipientAndNeverSelectsOrSavesForTheOwner() {
        val excerpts = listOf("I prefer to take the train.", "I speak German and Spanish.")
        val preview = LocalMemoryPreview(
            LocalReviewModel("example/test", false, "approved"),
            MobileTemporaryChatDestination(false, "example/test", "example", "test",
                "https://example.test", "binding", null),
            LocalMemoryBatch(excerpts, scanned = 12L, skipped = 2L, existing = 3, limited = false),
        )
        val book = LocalUiaBookResult.Book(2L, emptyList())
        var sends = 0
        val saved = mutableListOf<Set<Int>>()
        render {
            var result by remember { mutableStateOf<List<String>?>(null) }
            Column {
                HarwHeader(stringResource(R.string.local_review_title), onBack = {}) {}
                LocalMemoryReviewContent(
                    "Ari", book, preview, result, busy = null, issue = null,
                    onConfirm = { permitted ->
                        sends += 1
                        result = excerpts.filterIndexed { index, _ -> index in permitted }
                    }, onSave = { saved += it }, onClose = {},
                )
            }
        }
        ui.onNodeWithText("https://example.test", substring = true).assertIsDisplayed()
        ui.onNodeWithText(excerpts[0]).assertIsDisplayed()
        capture("memory-destination")
        text(R.string.local_review_hide).performClick()
        ui.onNodeWithText(excerpts[0]).assertDoesNotExist()
        text(R.string.local_review_show).performClick()
        ui.onNodeWithText(excerpts[0]).performClick()
        assertEquals(0, sends)
        text(R.string.local_review_send).performClick()
        assertEquals(1, sends)
        ui.onNodeWithText(excerpts[0]).assertDoesNotExist()
        assertTrue(saved.isEmpty())
        val application = RuntimeEnvironment.getApplication()
        ui.onNodeWithText(application.getString(R.string.local_review_save, 0)).assertIsNotEnabled()
        ui.onNodeWithText(excerpts[1]).performClick()
        assertTrue(saved.isEmpty())
        capture("memory-review")
        ui.onNodeWithText(application.getString(R.string.local_review_save, 1)).performClick()
        assertEquals(listOf(setOf(0)), saved)
    }

    @Test
    @Config(qualifiers = "en-w412dp-h1500dp-mdpi")
    fun broadLocalReviewStartsWithNoExternalDisclosureAndLetsTheOwnerCancelBetweenPages() {
        val excerpts = listOf("I prefer to take the train.", "I speak German and Spanish.")
        val preview = LocalMemoryPreview(
            LocalReviewModel("example/test", false, "approved"),
            MobileTemporaryChatDestination(false, "example/test", "example", "test",
                "https://example.test", "binding", null),
            LocalMemoryBatch(excerpts, scanned = 2L, skipped = 0L, existing = 0, limited = false, broader = true),
            pageEnds = listOf(1, 2),
        )
        val book = LocalUiaBookResult.Book(2L, emptyList())
        val application = RuntimeEnvironment.getApplication()
        val starts = mutableListOf<Set<Int>>()
        var closed = false
        render {
            var running by remember { mutableStateOf(false) }
            LocalMemoryReviewContent(
                "Ari", book, preview, result = null,
                busy = if (running) R.string.local_review_selecting else null, issue = null,
                onConfirm = { starts += it; running = true },
                onSave = { error("A review cannot save suggestions automatically") },
                onClose = { closed = true },
                progress = if (running) 1 to 2 else null,
            )
        }
        fun disclosure(selected: Int, pages: Int) {
            ui.onNodeWithText(application.getString(R.string.local_broad_external, selected, pages)).assertIsDisplayed()
        }
        ui.onNodeWithText("https://example.test", substring = true).assertIsDisplayed()
        disclosure(0, 0)
        text(R.string.local_review_send).assertIsNotEnabled()
        ui.onNodeWithText(excerpts.last()).performClick()
        disclosure(1, 1)
        text(R.string.local_broad_clear).performClick()
        disclosure(0, 0)
        excerpts.forEach { ui.onNodeWithText(it).performClick() }
        disclosure(2, 2)
        assertTrue(starts.isEmpty())
        text(R.string.local_review_send).performClick()
        assertEquals(listOf(setOf(0, 1)), starts)
        ui.onNodeWithText(application.getString(R.string.local_broad_progress, 1, 2)).assertIsDisplayed()
        text(R.string.common_cancel).performClick()
        assertTrue(closed)
    }

    @Test
    fun unconfirmedMemorySaveKeepsTheSelectionVisibleAndDisablesResubmission() {
        val excerpts = listOf("I prefer to take the train.")
        val preview = LocalMemoryPreview(
            LocalReviewModel("example/test", false, "approved"),
            MobileTemporaryChatDestination(false, "example/test", "example", "test",
                "https://example.test", "binding", null),
            LocalMemoryBatch(excerpts, scanned = 1L, skipped = 0L, existing = 0, limited = false),
        )
        val book = LocalUiaBookResult.Book(2L, emptyList())
        val application = RuntimeEnvironment.getApplication()
        val save = application.getString(R.string.local_review_save, 1)
        var closed = false
        render {
            var failure by remember { mutableStateOf<Int?>(null) }
            LocalMemoryReviewContent(
                "Ari", book, preview, excerpts, busy = null, issue = failure,
                onConfirm = {}, onSave = { failure = R.string.local_review_save_unconfirmed },
                onClose = { closed = true },
            )
        }
        ui.onNodeWithText(excerpts.single()).performClick()
        ui.onNodeWithText(save).performClick()
        text(R.string.local_review_save_unconfirmed).assertIsDisplayed()
        ui.onNodeWithText(excerpts.single()).assertIsDisplayed()
        ui.onNodeWithText(save).assertIsNotEnabled()
        assertTrue(!closed)
        text(R.string.common_back).performClick()
        assertTrue(closed)
    }

    @Test
    fun newChatKeepsTheEditorClearAndCollapsesToolsWhenTyping() {
        var sent = ""
        render {
            Column {
                HarwHeader(stringResource(R.string.directory_new_chat), onBack = {}) {
                    ConnectionBadge(WorkspaceState(phase = ConnectionPhase.CONNECTED))
                }
                var local by remember { mutableStateOf(true) }
                Column(
                    Modifier.weight(1f).fillMaxWidth().padding(pageInset, 12.dp),
                    verticalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    BackendSwitch(local, true, { local = it })
                    ChatOptionGroup {
                        ChatChoice(Icons.Outlined.Tune, stringResource(R.string.chat_quick_picker_model), "Local · 8B") {}
                        ChatChoice(Icons.Outlined.PersonOutline, "UIA", "Ari") {}
                        ChatChoice(Icons.Outlined.Bookmarks, stringResource(R.string.device_memory_button),
                            stringResource(R.string.uia_memory_profile_local_choice)) {}
                        ChatChoice(Icons.Outlined.FolderOpen, stringResource(R.string.directory_project),
                            stringResource(R.string.chat_project_auto), stringResource(R.string.directory_topic_explain)) {}
                    }
                    ChatOptionGroup {
                        ChatChoice(Icons.Outlined.Timer, stringResource(R.string.temporary_chat_title),
                            detail = stringResource(R.string.temporary_chat_entry_detail)) {}
                    }
                }
                var draft by remember { mutableStateOf(SessionDraft()) }
                PromptComposer(
                    draft, enabled = true, busy = false, hint = stringResource(R.string.chat_message_hint),
                    onEdit = { draft = draft.copy(text = it) }, onReview = {}, onDiscard = {},
                    onSend = { sent = draft.text }, onCommands = {}, onReload = {},
                )
            }
        }
        button(R.string.live_chat_commands).assertDoesNotExist()
        val editor = button(R.string.chat_message_hint)
        val frame = ui.onRoot().fetchSemanticsNode().boundsInRoot
        assertTrue(editor.fetchSemanticsNode().boundsInRoot.width > frame.width * 0.53f)
        assertTrue(editor.fetchSemanticsNode().boundsInRoot.bottom < frame.bottom - 8)
        capture("new-chat")
        button(R.string.chat_tools_open).performClick()
        button(R.string.live_chat_commands).assertIsDisplayed()
        button(R.string.chat_reply_reload).assertIsDisplayed()
        editor.performTextInput("A new idea")
        button(R.string.live_chat_commands).assertDoesNotExist()
        button(R.string.personal_uia_submit_send).performClick()
        assertEquals("A new idea", sent)
    }

    @Test
    fun transcriptKeepsVersionControlsAndEditing() {
        var edited = ""
        render {
            Column {
                HarwHeader("Weekend routes", onBack = {}, subtitle = "Local · 8B") {
                    IconButton(onClick = {}) { Icon(Icons.Outlined.Bookmarks, "Memory") }
                    IconButton(onClick = {}) { Icon(Icons.Outlined.PersonOutline, "Agent") }
                    IconButton(onClick = {}) { Icon(Icons.Outlined.Tune, "Options") }
                }
                Text("Project · Cycling", Modifier.padding(horizontal = pageInset),
                    style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
                LazyColumn(
                    Modifier.weight(1f), contentPadding = pageListPadding(),
                    verticalArrangement = Arrangement.spacedBy(14.dp),
                ) {
                    item {
                        MessageBlock("You", "Can we do a short ride before lunch?", TranscriptKind.USER,
                            onRegenerate = {}, onEdit = { edited = it }, onFork = {}, nav = VersionNav(2, 2, {}, null))
                    }
                    item {
                        MessageBlock("Ari", "Try the riverside loop. The path is flat and the return leg stays close to the train.\n\n" +
                            "**Plan for 90 minutes**\n\n- 09:00 · Start at the footbridge\n- 09:45 · Break by the lake\n- 10:30 · Back at the station",
                            TranscriptKind.ASSISTANT, onFork = {})
                    }
                    item { MessageBlock("You", "Add a coffee stop?", TranscriptKind.USER, onEdit = { edited = it }) }
                }
                PromptComposer(
                    SessionDraft(), enabled = true, busy = false, hint = stringResource(R.string.chat_message_hint),
                    onEdit = {}, onReview = {}, onDiscard = {}, onSend = {}, onCommands = {},
                )
            }
        }
        ui.onNodeWithText("2/2").assertIsDisplayed()
        button(R.string.live_chat_older).assertIsEnabled()
        val title = ui.onNodeWithText("Weekend routes").fetchSemanticsNode().boundsInRoot
        assertTrue(title.height < 40f && title.width > 90f)
        capture("session")
        // The text stays editable without stealing the main draft.
        ui.onNode(
            SemanticsMatcher.keyIsDefined(SemanticsActions.CustomActions) and
                hasAnyDescendant(hasText("Can we do a short ride before lunch?")),
        ).performSemanticsAction(SemanticsActions.CustomActions) { actions ->
            assertTrue(actions.single { it.label == label(R.string.conversation_message_actions) }.action())
        }
        ui.onNodeWithText(label(R.string.live_chat_edit)).performClick()
        ui.onNode(hasContentDescription(label(R.string.live_chat_edit)) and hasSetTextAction()).performTextInput("Plan! ")
        ui.onAllNodesWithContentDescription(label(R.string.personal_uia_submit_send))[0].performClick()
        assertTrue(edited.contains("Plan!"))
    }

    @Test
    fun personalChatRetainsAnExplicitPurposeWhenTypingClosesTheTools() {
        val permit = PersonalUiaComposerPermit(choiceSupported = true)
        val choice = PersonalUiaTurnChoice()
        var sent = ""
        render {
            Column(Modifier.fillMaxSize().padding(pageInset)) {
                PersonalUiaComposer(
                    permit, "Message", "Send", "4 KiB", "Paused", "Reopen", true, {},
                    canSubmitNow = { true }, readingPart = { false }, onSubmit = { sent = it }, choice = choice,
                )
            }
        }
        val purpose = label(R.string.uia_turn_purpose).substringBefore("%").trim()
        ui.onNodeWithText(purpose, substring = true).assertDoesNotExist()
        button(R.string.chat_tools_open).performClick()
        ui.onNodeWithText(purpose, substring = true).performClick()
        text(R.string.uia_turn_purpose_research).performClick()
        ui.onNode(hasSetTextAction()).performTextInput("Tell me about tides")
        button(R.string.chat_tools_open).assertIsDisplayed()
        ui.onNodeWithText(label(R.string.uia_turn_purpose_research), substring = true).assertIsDisplayed()
        ui.onNodeWithContentDescription("Send").performClick()
        assertEquals("Tell me about tides", sent)
        assertTrue(permit.used && !choice.isDefault)
    }

    @Test
    @Config(qualifiers = "de-w360dp-h320dp-mdpi")
    fun aLongWorkPanelLeavesTheRoomEditorOnScreen() {
        val id = UiaRoomId.parse("uia-local-v1:0123456789abcdef0123456789abcdef")!!
        val pairs = listOf(UiaCommittedPair("Ideen?", "Wie wäre es mit einer Pause?"))
        val snapshot = UiaRoomSnapshot.fromCore(UiaRoomUnlockLease(id), 1L, pairs)!!
        render(scale = 1.3f) {
            UiaRoomPanel(
                UiaRoomState.Open(snapshot, UiaRoomWork.Idle),
                onRequestUnlock = {}, onRetryOpen = {}, onSubmit = { true },
                onRequestCancel = { false }, onDismissIssue = { _, _ -> },
                linkedWorkCard = { repeat(15) { Text("Weitere Hinweise · ${it + 1}") } },
            )
        }
        val input = ui.onNode(hasSetTextAction()).assertIsDisplayed().fetchSemanticsNode().boundsInRoot
        val frame = ui.onRoot().fetchSemanticsNode().boundsInRoot
        val info = ui.onNodeWithText("Weitere Hinweise · 1").assertIsDisplayed().fetchSemanticsNode().boundsInRoot
        assertTrue(info.bottom <= input.top && input.bottom <= frame.bottom - 4f && input.height >= 44f)
    }

    @Test
    fun privateAssistantKeepsTheDraftAndSendsThroughTheRoom() {
        val id = UiaRoomId.parse("uia-local-v1:0123456789abcdef0123456789abcdef")!!
        val pairs = listOf(
            UiaCommittedPair("Help me name my herb garden.", "How about The Green Corner?"),
            UiaCommittedPair("Which herbs suit a sunny spot?", "Basil, thyme and rosemary all like sun. Give the basil its own pot so you can water it more often."),
        )
        val snapshot = UiaRoomSnapshot.fromCore(UiaRoomUnlockLease(id), 2L, pairs)!!
        val state = UiaRoomState.Open(snapshot, UiaRoomWork.Idle)
        var sent = ""
        render {
            Column {
                HarwHeader("Ari", onBack = {}) {
                    AssistantModeBadge(AssistantMode.PrivateLocal)
                }
                PrivateRoomToolbar(PrivateRoomTools("Local · 8B", true, {}, {}, false, {})) {
                    IconButton(onClick = {}) { Icon(Icons.Outlined.Bookmarks, "Memory") }
                    IconButton(onClick = {}) { Icon(Icons.Outlined.EventNote, "Notes") }
                }
                UiaRoomPanel(
                    state, onRequestUnlock = {}, onRetryOpen = {}, onSubmit = { sent = it.text; true },
                    onRequestCancel = { false }, onDismissIssue = { _, _ -> }, modifier = Modifier.weight(1f),
                    answerer = UiaRoomAnswerer("Ari", UiaRoomDestination.OnDevice, UiaRoomPersonaNotice.None),
                )
            }
        }
        ui.onNodeWithText(pairs.last().reply).assertIsDisplayed()
        capture("assistant")
        ui.onNode(hasSetTextAction()).performTextInput("A few more ideas?")
        button(R.string.local_uia_room_send).assertIsEnabled().performClick()
        assertEquals("A few more ideas?", sent)
    }

    @Test
    @Config(qualifiers = "de-w320dp-h720dp-mdpi")
    fun narrowWindowWithLargeTextWrapsInsteadOfOverlappingTheTitleAndTools() {
        render(scale = 1.5f, dark = false) {
            Column {
                HarwHeader("Harw", onBack = {}) {
                    IconButton(onClick = {}) { Icon(Icons.Outlined.Bookmarks, "Memory") }
                    IconButton(onClick = {}) { Icon(Icons.Outlined.EventNote, "Notes") }
                    IconButton(onClick = {}) { Icon(Icons.Outlined.Tune, "Options") }
                    IconButton(onClick = {}) { Icon(Icons.Outlined.Settings, "Settings") }
                }
                LazyColumn(Modifier.weight(1f), contentPadding = pageListPadding()) {
                    item { MessageBlock("Du", "Vorschläge für eine kurze Tour?", TranscriptKind.USER, onEdit = {}, onFork = {}) }
                    item { MessageBlock("Harw", "Am Fluss entlang und dann zurück zum Bahnhof.", TranscriptKind.ASSISTANT) }
                }
                PromptComposer(
                    SessionDraft(), enabled = true, busy = false, hint = stringResource(R.string.chat_message_hint),
                    onEdit = {}, onReview = {}, onDiscard = {}, onSend = {}, onCommands = {},
                )
            }
        }
        val bounds = ui.onAllNodesWithText("Harw", useUnmergedTree = true)[0].fetchSemanticsNode().boundsInRoot
        val tools = ui.onNodeWithContentDescription("Memory").fetchSemanticsNode().boundsInRoot
        assertTrue(bounds.height < 60 && (bounds.bottom <= tools.top || bounds.right <= tools.left))
        val send = button(R.string.personal_uia_submit_send).fetchSemanticsNode().boundsInRoot
        val input = button(R.string.chat_message_hint).fetchSemanticsNode().boundsInRoot
        assertTrue(send.left >= input.right && input.width > 145f)
        capture("narrow-large-text")
    }

    @Test
    @Config(qualifiers = "de-w320dp-h720dp-mdpi")
    fun privateModelAndActionsUseSeparateRowsWithLargeType() {
        val model = "Modell mit einem sehr langen Namen"
        var selected = false
        render(scale = 1.5f) {
            Column {
                HarwHeader("Ari", onBack = {}) { AssistantModeBadge(AssistantMode.PrivateLocal) }
                PrivateRoomToolbar(PrivateRoomTools(model, true, { selected = true }, {}, false, {})) {
                    IconButton(onClick = {}) { Icon(Icons.Outlined.Bookmarks, "Memory") }
                    IconButton(onClick = {}) { Icon(Icons.Outlined.EventNote, "Notes") }
                }
            }
        }
        val modelBox = ui.onNodeWithText(model).fetchSemanticsNode().boundsInRoot
        val memory = ui.onNodeWithContentDescription("Memory").fetchSemanticsNode().boundsInRoot
        val notes = ui.onNodeWithContentDescription("Notes").fetchSemanticsNode().boundsInRoot
        val frame = ui.onRoot().fetchSemanticsNode().boundsInRoot
        assertTrue(modelBox.left >= 12f && modelBox.width > frame.width * 0.7f && modelBox.bottom <= memory.top)
        assertTrue(memory.right <= notes.left && notes.right <= frame.right - 12f)
        ui.onNodeWithText(model).performClick()
        assertTrue(selected)
    }

    @Test
    @Config(qualifiers = "de-w320dp-h720dp-mdpi")
    fun largeInboxFiltersWrapWithinTheCardAndClearingTheQueryKeepsTheFilter() {
        var filter by mutableStateOf(DodInboxFilter.All)
        var query by mutableStateOf("")
        render(scale = 1.5f) {
            Column {
                DodCard { DodInboxSearch(query, { query = it }, DodInboxFilter.entries, filter, { filter = it }) { it.label } }
            }
        }
        val frame = ui.onRoot().fetchSemanticsNode().boundsInRoot
        val chips = DodInboxFilter.entries.map { text(it.label).fetchSemanticsNode().boundsInRoot }
        assertTrue(chips.all { it.left >= 24f && it.right <= frame.right - 24f && it.width > 0f })
        assertTrue(chips.first().bottom <= chips.last().top)
        val last = DodInboxFilter.entries.last()
        text(last.label).performClick()
        button(R.string.dod_inbox_search_page).performTextInput("Dienst")
        button(R.string.dod_inbox_clear_search).performClick()
        ui.runOnIdle {
            assertEquals("", query)
            assertEquals(last, filter)
        }
    }

    @Test
    @Config(qualifiers = "de-w320dp-h720dp-mdpi")
    fun narrowDoDHeaderKeepsTheNodeAndTheMenuReachableWithManyQuestions() {
        var selected by mutableStateOf(DodSection.Decisions)
        val server = "gateway-mobile"
        var refresh = false
        render(scale = 1.5f) {
            Column {
                HomeDestinationSwitch(HomeDestination.Dod, true, 120u) {}
                DodScreenHeader(server, true, selected, 120u, { refresh = true }, { selected = it })
            }
        }
        val serverBox = ui.onNodeWithText(server).fetchSemanticsNode().boundsInRoot
        val menu = text(DodSection.Decisions.label)
        val labelBox = menu.fetchSemanticsNode().boundsInRoot
        val reload = button(R.string.unified_home_refresh)
        assertTrue(labelBox.width > 145f && labelBox.bottom <= serverBox.top)
        assertTrue(labelBox.right <= reload.fetchSemanticsNode().boundsInRoot.left)
        reload.performClick()
        assertTrue(refresh)
        menu.performClick()
        text(DodSection.Inbox.label).performClick()
        assertEquals(DodSection.Inbox, selected)
    }

    @Test
    fun delayedInboxKeepsFiltersAndAdviceSeparate() {
        var asked = false
        render {
            var filter by remember { mutableStateOf(DodInboxFilter.All) }
            var query by remember { mutableStateOf("") }
            Column {
                HarwWorkspaceHeader("Security Center") { ConnectionBadge(WorkspaceState(phase = ConnectionPhase.CONNECTED)) }
                HomeDestinationSwitch(HomeDestination.Dod, true, null) {}
                DodScreenHeader("Example gateway", true, DodSection.Inbox, null, {}, {})
                LazyColumn(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                    item { DodNoticeCard(
                        stringResource(R.string.dod_notice_legacy_title),
                        stringResource(R.string.dod_notice_legacy_unknown), DodTone.Attention,
                    ) }
                    item { DodQuestionIntro(
                        DodInboxEmpty(R.string.dod_question_empty_delayed, R.string.dod_question_empty_delayed_text),
                    ) { asked = true } }
                    item { DodCard {
                        DodInboxSearch(query, { query = it }, DodInboxFilter.entries, filter, { filter = it }) { it.label }
                    } }
                }
            }
        }
        val heading = text(R.string.dod_question_section).fetchSemanticsNode().boundsInRoot
        assertTrue(heading.left >= 24f)
        capture("dod-inbox")
        text(R.string.dod_inbox_filter_answered).performClick()
        assertTrue(!asked)
        text(R.string.dod_chat_ask).performClick()
        assertTrue(asked)
    }

    @Test
    fun remoteAdviceRequiresConsentAndOneModelReceivesOnlyThisConversation() {
        val native = TestModel()
        val facts = DodHelpFacts(
            R.string.dod_question_found_title, R.string.dod_question_found_meaning, null,
            listOf(R.string.dod_question_block_delayed), specific = true, uncertain = true,
        )
        var valid = true
        val visit = renderHelp(native, facts) { valid }
        text(R.string.dod_chat_suggest_response).performClick()
        assertTrue(native.sent.isEmpty())
        button(R.string.temporary_chat_send).performClick()
        text(R.string.dod_chat_external).assertIsDisplayed()
        text(R.string.common_cancel).performClick()
        assertTrue(native.sent.isEmpty())
        button(R.string.temporary_chat_send).performClick()
        text(R.string.temporary_chat_send).performClick()
        ui.waitUntil(20_000) { visit.turns.singleOrNull()?.answer == native.answer }
        val first = label(R.string.dod_chat_suggest_response)
        assertTrue(native.sent.single().endsWith(first))
        assertEquals(first, visit.turns.single().question)
        assertTrue(native.sent.single().contains(label(R.string.dod_question_block_delayed)))
        capture("dod-assistant")
        button(R.string.dod_chat_hint).performTextInput("What else can I check?")
        button(R.string.temporary_chat_send).performClick()
        ui.waitUntil(20_000) { native.sent.size == 2 }
        ui.runOnIdle { valid = false }
        button(R.string.dod_chat_hint).performTextInput("This must stay here")
        button(R.string.temporary_chat_send).performClick()
        assertEquals(2, native.sent.size)
        button(R.string.dod_chat_end).performClick()
        ui.runOnIdle {
            assertTrue(native.ended)
            assertTrue(visit.turns.isEmpty() && visit.draft.isEmpty() && visit.destination == null)
        }
    }

    @Test
    fun dismissingDoDChatConfirmsWhenItHasContent() {
        val events = mutableListOf<String>()
        requestDodChatDismiss(hasContent = true, confirm = { events += "confirm" }, close = { events += "close" })
        assertEquals(listOf("confirm"), events)

        requestDodChatDismiss(hasContent = false, confirm = { events += "confirm" }, close = { events += "close" })
        assertEquals(listOf("confirm", "close"), events)
    }

    @Test
    fun onDeviceAdviceNeedsNoProviderConsentAndClosingDropsLateReplies() {
        val native = TestModel(onDevice = true, holdReply = true)
        val facts = DodHelpFacts(
            R.string.dod_question_section, null, null, listOf(R.string.dod_question_block_delayed),
            specific = false, uncertain = true,
        )
        val visit = renderHelp(native, facts)
        text(R.string.dod_chat_suggest_delayed).performClick()
        button(R.string.temporary_chat_send).performClick()
        ui.waitUntil(20_000) { native.streaming != null }
        text(R.string.dod_chat_external).assertDoesNotExist()
        button(R.string.temporary_chat_stop).assertIsEnabled().performClick()
        assertTrue(native.stopped)
        button(R.string.dod_chat_end).performClick()
        ui.runOnIdle { native.streaming!!.onText("Late reply") }
        ui.runOnIdle {
            assertTrue(native.ended)
            assertTrue(visit.turns.isEmpty() && visit.draft.isEmpty() && visit.running == null)
        }
    }

    private fun renderHelp(
        native: TestModel, facts: DodHelpFacts, current: () -> Boolean = { true },
    ): TemporaryChatVisit {
        lateinit var visit: TemporaryChatVisit
        render {
            val context = LocalContext.current
            val jobs = rememberCoroutineScope()
            visit = remember {
                TemporaryChatVisit(
                    context, jobs, modelInput = { question -> facts.message(question) { context.getString(it) } },
                    openChat = { _, _, _ -> native },
                )
            }
            DisposableEffect(visit) {
                visit.prepare()
                onDispose { visit.end() }
            }
            Box(Modifier.fillMaxSize().padding(12.dp), contentAlignment = Alignment.BottomCenter) {
                DodChatPanel(
                    visit, facts, current = current, startLocal = null, confirmLeaving = false,
                    onConfirmLeaving = {}, onClose = visit::end,
                )
            }
        }
        ui.waitUntil(20_000) { visit.destination != null }
        return visit
    }

    private class TestModel(
        val onDevice: Boolean = false, val holdReply: Boolean = false,
    ) : TemporaryChatInterface {
        var stopped = false
        var streaming: TemporaryChatObserver? = null
        val sent = mutableListOf<String>()
        val answer = "Keep the normal check while the list is delayed. Verify the service and its destination before changing how this report is handled."
        var ended = false
        override fun destination() = if (onDevice) MobileTemporaryChatDestination(
            true, "local/demo", "", "Example", "", "local-binding", null,
        ) else MobileTemporaryChatDestination(
            false, "example/demo", "Demo", "Example", "https://example.invalid", "test-binding", null,
        )
        override suspend fun send(
            text: String, memories: List<MobileDeviceMemorySelector>, confirmedDestination: String?, observer: TemporaryChatObserver,
        ): MobileTemporaryChatReply {
            check(memories.isEmpty() && !ended)
            sent.add(text)
            if (holdReply) {
                streaming = observer
                kotlinx.coroutines.awaitCancellation()
            }
            return MobileTemporaryChatReply(answer, false, 0u)
        }
        override fun stop() { stopped = true }
        override fun end() { ended = true }
    }
}
