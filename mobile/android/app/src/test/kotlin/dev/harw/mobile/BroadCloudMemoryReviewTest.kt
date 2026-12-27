package dev.harw.mobile

import android.app.Application
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.MaterialTheme
import androidx.compose.runtime.mutableStateOf
import androidx.compose.ui.Modifier
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.assertIsNotEnabled
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performScrollTo
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import uniffi.harw_mobile_ffi.MobileMemoryAccess
import uniffi.harw_mobile_ffi.MobileMemorySource
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerCommand as Command
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerResult as Outcome

@RunWith(RobolectricTestRunner::class)
@Config(application = Application::class, sdk = [35], qualifiers = "en-w360dp-h720dp-mdpi")
class BroadCloudMemoryReviewTest {
    @get:Rule val ui = createComposeRule()

    private fun label(id: Int, vararg args: Any) = RuntimeEnvironment.getApplication().getString(id, *args)

    private val source = MobileMemorySource(
        space = "private", project = false, shared = false, online = true,
        writable = true, readPosition = null, selectedWrite = true,
    )
    private val rights = MobileMemoryAccess(
        view = true, save = true, forget = false, select = false, revoke = false,
        share = true, settings = false, release = false, rescan = true, broadRescan = true,
    )
    private val overview = Outcome.Sources(false, rights, 7uL, listOf(source))
    private val preview = Outcome.BroadMemoryRescanPreview("private", "provider", "model", "https://example.test")

    @Test
    fun broadModeRequiresAnAdvertisedCapabilityAndAnAuthorizedPrivateDestination() {
        assertEquals(source, overview.broadCloudRescanTarget())
        val older = overview.copy(access = rights.copy(broadRescan = false))
        assertEquals(source, older.cloudRescanTarget())
        val refused = listOf(
            older, overview.copy(partial = true), overview.copy(revision = 0uL),
            overview.copy(access = rights.copy(rescan = false)),
            overview.copy(access = rights.copy(save = false)), overview.copy(access = rights.copy(share = false)),
            overview.copy(sources = listOf(source.copy(project = true))),
            overview.copy(sources = listOf(source.copy(shared = true))),
            overview.copy(sources = listOf(source.copy(online = false))),
            overview.copy(sources = listOf(source.copy(writable = false))),
            overview.copy(sources = listOf(source, source)),
        )
        refused.forEach {
            assertNull(it.broadCloudRescanTarget())
            assertFalse(Command.PreviewBroadMemoryRescan.matchesCloudMemoryPage(it))
        }
    }

    @Test
    fun confirmationAndCancellationCannotReuseAQuickReviewPage() {
        val quickPreview = Outcome.MemoryRescanPreview("private", "provider", "model", null)
        val pending = Outcome.BroadMemoryRescanPending(0u, 4u)
        assertTrue(Command.PreviewBroadMemoryRescan.matchesCloudMemoryPage(overview))
        assertTrue(Command.PreviewBroadMemoryRescan.matchesBroadMemoryReply(overview, preview))
        assertFalse(Command.PreviewBroadMemoryRescan.matchesBroadMemoryReply(overview, preview.copy(space = "different")))
        assertTrue(Command.BroadRescanMemory.writesOwnerState())
        assertTrue(Command.CancelBroadMemoryRescan.writesOwnerState())
        assertFalse(Command.BroadMemoryRescanStatus.writesOwnerState())
        assertTrue(Command.BroadRescanMemory.matchesCloudMemoryPage(preview))
        assertFalse(Command.BroadRescanMemory.matchesCloudMemoryPage(quickPreview))
        assertFalse(Command.RescanMemory.matchesCloudMemoryPage(preview))
        assertFalse(Command.RescanMemory.matchesBroadMemoryReply(quickPreview, pending))
        assertFalse(Command.BroadMemoryRescanStatus.matchesCloudMemoryPage(Outcome.MemoryRescanPending))
        assertFalse(Command.CancelBroadMemoryRescan.matchesCloudMemoryPage(Outcome.MemoryRescanPending))
        assertTrue(Command.CancelBroadMemoryRescan.matchesCloudMemoryPage(pending))
        assertSame(Command.BroadMemoryRescanStatus, cloudMemoryRefresh(Command.Memory, pending))
    }

    @Test
    fun thePermissionReviewNamesTheModelAndRepeatsTheBroadDisclosure() {
        val reviews = mutableListOf<Pair<Command, String>>()
        ui.setContent {
            MaterialTheme {
                Column(Modifier.verticalScroll(rememberScrollState())) {
                    BroadCloudMemoryRescanPreview(preview, OwnerActions(
                        canChange = true, load = { error("Preview must never send a request") },
                        review = { command, detail -> reviews.add(command to detail) }, changed = {},
                        memoryServer = "fixture-server", canReviewWaitingMemories = true,
                    ))
                }
            }
        }
        ui.runOnIdle { assertTrue(reviews.isEmpty()) }
        ui.onNodeWithText(label(R.string.memory_rescan_cloud_confirm)).performScrollTo().performClick()
        ui.runOnIdle {
            val (command, disclosure) = reviews.single()
            assertSame(Command.BroadRescanMemory, command)
            assertTrue(disclosure.contains(label(R.string.broad_memory_review_title)))
            assertTrue(disclosure.contains(label(R.string.memory_rescan_cloud_model, "provider", "model")))
            assertTrue(disclosure.contains(label(R.string.memory_rescan_cloud_origin, "https://example.test")))
            assertTrue(disclosure.contains(label(R.string.broad_memory_review_scope)))
            assertTrue(disclosure.contains(label(R.string.broad_memory_review_excerpts)))
            assertTrue(disclosure.contains(label(R.string.broad_memory_review_expiry)))
        }
    }

    @Test
    fun thePendingPanelReportsProgressAndOnlyRequestsAManualStatusOrStopReview() {
        val pending = mutableStateOf(Outcome.BroadMemoryRescanPending(0u, 0u))
        val allowed = mutableStateOf(false)
        val reads = mutableListOf<Command>()
        val writes = mutableListOf<Pair<Command, String>>()
        ui.setContent {
            MaterialTheme {
                Column {
                    BroadCloudMemoryRescanPending(pending.value, OwnerActions(
                        allowed.value, { reads.add(it) }, { command, detail -> writes.add(command to detail) }, {},
                    ))
                }
            }
        }
        ui.onNodeWithText(label(R.string.broad_memory_review_scanning)).assertIsDisplayed()
        val stop = ui.onNodeWithText(label(R.string.broad_memory_review_stop))
        stop.assertIsNotEnabled()
        ui.runOnIdle {
            assertTrue(reads.isEmpty() && writes.isEmpty())
            pending.value = Outcome.BroadMemoryRescanPending(2u, 4u)
            allowed.value = true
        }
        ui.onNodeWithText(label(R.string.broad_memory_review_progress, "2", "4")).assertIsDisplayed()
        ui.onNodeWithText(label(R.string.memory_rescan_cloud_status)).performClick()
        stop.performClick()
        ui.runOnIdle {
            assertEquals(listOf(Command.BroadMemoryRescanStatus), reads)
            assertEquals(listOf(Command.CancelBroadMemoryRescan to label(R.string.broad_memory_review_stop_warning)), writes)
        }
    }

    @Test
    fun anAcceptedStopShowsNoNewSuggestionsButACompletedRunStillOffersReview() {
        val report = mutableStateOf(Outcome.BroadMemoryRescanned(9u, 1u, 0u, 2u, false, 1u, 4u, true))
        ui.setContent {
            MaterialTheme {
                Column {
                    BroadCloudMemoryRescanResult(report.value, OwnerActions(
                        true, {}, { _, _ -> }, {}, canReviewWaitingMemories = true,
                    ))
                }
            }
        }
        val stopped = ui.onNodeWithText(label(R.string.broad_memory_review_cancelled))
        val review = ui.onNodeWithText(label(R.string.memory_rescan_cloud_review))
        stopped.assertIsDisplayed()
        review.assertDoesNotExist()
        ui.runOnIdle { report.value = report.value.copy(added = 3u, completed = 4u, cancelled = false) }
        stopped.assertDoesNotExist()
        ui.onNodeWithText(label(R.string.memory_rescan_cloud_counts, "9", "1", "3", "2")).assertIsDisplayed()
        review.assertIsDisplayed()
    }
}
