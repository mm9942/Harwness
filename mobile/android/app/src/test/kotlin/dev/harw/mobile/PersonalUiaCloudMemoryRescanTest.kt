package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileMemoryAccess
import uniffi.harw_mobile_ffi.MobileMemorySource
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerCommand as Command
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerResult as Outcome

class PersonalUiaCloudMemoryRescanTest {
    private fun access(save: Boolean = true, share: Boolean = true) = MobileMemoryAccess(
        view = true, save = save, forget = false, select = false, revoke = false,
        share = share, settings = false, release = false, rescan = true,
    )

    private fun source(
        selected: Boolean = true, project: Boolean = false, shared: Boolean = false,
        online: Boolean = true, writable: Boolean = true,
    ) = MobileMemorySource(
        space = "host-selected", project = project, shared = shared, online = online,
        writable = writable, readPosition = null, selectedWrite = selected,
    )

    private fun overview(
        rows: List<MobileMemorySource> = listOf(source()), partial: Boolean = false,
        revision: ULong = 7uL, save: Boolean = true, share: Boolean = true,
    ) = Outcome.Sources(partial, access(save, share), revision, rows)

    @Test
    fun onlyACompleteExistingSelectedPersonalDestinationOffersThePreview() {
        assertEquals("host-selected", overview().cloudRescanTarget()?.space)
        // Read selection is not required for this exact host-selected write destination.
        assertNotNull(overview().cloudRescanTarget())
        assertTrue(overview().canPreviewCloudRescan(canReviewWaiting = true))
        assertFalse(overview().canPreviewCloudRescan(canReviewWaiting = false))
        val refused = listOf(
            overview(partial = true), overview(revision = 0uL), overview(save = false), overview(share = false),
            overview().copy(access = access().copy(rescan = false)),
            overview(rows = emptyList()), overview(rows = listOf(source(), source())),
            overview(rows = listOf(source(selected = false))), overview(rows = listOf(source(project = true))),
            overview(rows = listOf(source(shared = true))), overview(rows = listOf(source(online = false))),
            overview(rows = listOf(source(writable = false))),
        )
        refused.forEach { assertNull(it.cloudRescanTarget()) }
    }

    @Test
    fun explicitStartIsTheOnlyRescanWriteAndAlwaysRequiresConfirmation() {
        assertTrue(Command.RescanMemory.writesOwnerState())
        assertTrue(Command.RescanMemory.changesMemory())
        for (command in listOf(Command.PreviewMemoryRescan, Command.MemoryRescanStatus)) {
            assertFalse(command.writesOwnerState())
            assertFalse(command.changesMemory())
            assertTrue(command.isCloudMemoryRescan())
        }
        assertTrue(Command.RescanMemory.isCloudMemoryRescan())
        assertFalse(Command.Memory.isCloudMemoryRescan())
    }

    @Test
    fun aScanCannotStartFromAnOverviewOrRestartFromAPendingPage() {
        val preview = Outcome.MemoryRescanPreview("host-selected", "provider", "model", "https://example.test")
        val pending = Outcome.MemoryRescanPending
        assertTrue(Command.PreviewMemoryRescan.matchesCloudMemoryPage(overview()))
        assertFalse(Command.PreviewMemoryRescan.matchesCloudMemoryPage(overview(partial = true)))
        assertTrue(Command.RescanMemory.matchesCloudMemoryPage(preview))
        assertFalse(Command.RescanMemory.matchesCloudMemoryPage(overview()))
        assertFalse(Command.RescanMemory.matchesCloudMemoryPage(pending))
        assertTrue(Command.MemoryRescanStatus.matchesCloudMemoryPage(pending))
        assertFalse(Command.MemoryRescanStatus.matchesCloudMemoryPage(preview))
        assertFalse(Command.MemoryRescanStatus.matchesCloudMemoryPage(null))
        assertFalse(Command.PreviewMemoryRescan.matchesCloudMemoryPage(pending))
    }

    @Test
    fun refreshingAPendingScanOnlyReadsItsStatus() {
        assertSame(Command.MemoryRescanStatus, cloudMemoryRefresh(Command.Memory, Outcome.MemoryRescanPending))
        assertSame(Command.Memory, cloudMemoryRefresh(Command.Memory, null))
        assertSame(Command.Memory, cloudMemoryRefresh(Command.Memory, Outcome.MemoryRescanned(8u, 2u, 3u, 3u, true)))
    }

    @Test
    fun waitingCandidateNavigationIsExplicitSingleUseAndBoundToTheRequestedContext() {
        val state = PersonalUiaRememberState()
        assertNull(state.waitingListRequest)
        state.requestWaitingList("named-thread")
        val first = requireNotNull(state.waitingListRequest)
        assertEquals("named-thread", first.thread)
        state.requestWaitingList(null)
        val newer = requireNotNull(state.waitingListRequest)
        assertFalse(state.takeWaitingListRequest(first, "named-thread", true))
        assertSame(newer, state.waitingListRequest)
        assertNull(newer.thread)
        assertTrue(state.takeWaitingListRequest(newer, null, true))
        assertFalse(state.takeWaitingListRequest(newer, null, true))
        state.requestWaitingList("another-thread")
        state.clear()
        assertNull(state.waitingListRequest)
    }

    @Test
    fun switchingAccountOrThreadOrLosingTheGrantDropsNavigationWithoutReplay() {
        val original = PersonalUiaRememberState()
        val other = PersonalUiaRememberState()
        original.requestWaitingList("one")
        val request = requireNotNull(original.waitingListRequest)
        assertFalse(other.takeWaitingListRequest(request, "one", true))
        assertFalse(original.takeWaitingListRequest(request, "two", true))
        assertFalse(original.takeWaitingListRequest(request, "one", true))

        original.requestWaitingList(null)
        val denied = requireNotNull(original.waitingListRequest)
        assertFalse(original.takeWaitingListRequest(denied, null, false))
        assertNull(original.waitingListRequest)
        assertFalse(original.takeWaitingListRequest(denied, null, true))
    }
}
