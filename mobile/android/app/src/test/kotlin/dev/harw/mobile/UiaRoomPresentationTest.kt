package dev.harw.mobile

import java.util.UUID
import org.junit.Assert.*
import org.junit.Test
import uniffi.harw_mobile_ffi.UiaModelChoice

class UiaRoomPresentationTest {
    private val roomId = UiaRoomId.parse("uia-local-v1:0123456789abcdef0123456789abcdef")!!

    @Test fun changingAChatOnlyRefreshesChatsWhileAnInheritedModelRefreshesBoth() {
        val room = localUiaModelRevision.value
        val chat = localChatModelRevision.value
        notifyChatModelChange()
        assertEquals(room, localUiaModelRevision.value)
        assertEquals(chat + 1, localChatModelRevision.value)
        notifyRoomModelChange()
        assertEquals(room + 1, localUiaModelRevision.value)
        assertEquals(chat + 2, localChatModelRevision.value)
    }

    @Test fun roomIdCannotBeARegularCodingSessionOrForgedPath() {
        assertNull(UiaRoomId.parse("session/0123456789abcdef0123456789abcdef"))
        assertNull(UiaRoomId.parse("uia-local-v1:../0123456789abcdef0123456789abc"))
        assertNull(UiaRoomId.parse("uia-local-v1:00000000000000000000000000000000"))
        assertNull(UiaRoomId.parse("uia-local-v1:0123456789ABCDEF0123456789ABCDEF"))
        assertEquals(roomId, UiaRoomId.parse("uia-local-v1:0123456789abcdef0123456789abcdef"))
    }

    @Test fun lockedLoadingAndProcessingNeverAdmitASubmission() {
        val lease = UiaRoomUnlockLease(roomId)
        val snapshot = UiaRoomSnapshot.fromCore(lease, 0, emptyList())!!
        assertNull(prepareUiaRoomSend(UiaRoomState.Locked, "hello"))
        assertNull(prepareUiaRoomSend(UiaRoomState.Opening, "hello"))
        assertNull(prepareUiaRoomSend(UiaRoomState.Unavailable(UiaRoomIssue.Vault), "hello"))
        assertNull(prepareUiaRoomSend(UiaRoomState.Open(snapshot, UiaRoomWork.Processing(UiaRoomAttempt())), "hello"))
    }

    @Test fun sendBindsTheExactUnlockAndRevisionAndDoesNotAppendOptimistically() {
        val original = UiaRoomUnlockLease(roomId)
        val fresh = UiaRoomUnlockLease(roomId)
        val snapshot = UiaRoomSnapshot.fromCore(original, 1, listOf(UiaCommittedPair("question", "answer")))!!
        val state = UiaRoomState.Open(snapshot, UiaRoomWork.Idle)
        val request = prepareUiaRoomSend(state, "  next\n")!!
        assertSame(original, request.lease)
        assertNotEquals(fresh, request.lease)
        assertEquals(1L, request.expectedRevision)
        assertEquals("next", request.text)
        assertEquals(1, state.snapshot.pairs.size)
        assertFalse(request.toString().contains("next"))
    }

    @Test fun staleComposedButtonCannotSendAfterLockOrReopeningSameRoom() {
        val lease = UiaRoomUnlockLease(roomId)
        val snapshot = UiaRoomSnapshot.fromCore(lease, 0, emptyList())!!
        val request = prepareUiaRoomSend(UiaRoomState.Open(snapshot, UiaRoomWork.Idle), "private text")!!
        val newUnlock = UiaRoomSnapshot.fromCore(UiaRoomUnlockLease(roomId), 0, emptyList())!!
        assertFalse(request.isFor(UiaRoomState.Locked))
        assertFalse(request.isFor(UiaRoomState.Open(newUnlock, UiaRoomWork.Idle)))
        assertFalse(request.isFor(UiaRoomState.Open(snapshot, UiaRoomWork.Processing(UiaRoomAttempt()))))
        assertTrue(request.isFor(UiaRoomState.Open(snapshot, UiaRoomWork.Idle)))
    }

    @Test fun staleCancelCannotInterruptAnotherTurnAtTheSameRevision() {
        val lease = UiaRoomUnlockLease(roomId)
        val snapshot = UiaRoomSnapshot.fromCore(lease, 0, emptyList())!!
        val state = UiaRoomState.Open(snapshot, UiaRoomWork.Processing(UiaRoomAttempt()))
        val replacement = UiaRoomState.Open(snapshot, UiaRoomWork.Processing(UiaRoomAttempt()))
        val cancel = prepareUiaRoomCancel(state)!!
        assertTrue(cancel.isFor(state))
        assertFalse(cancel.isFor(replacement))
        assertFalse(cancel.isFor(UiaRoomState.Locked))
    }

    @Test fun failedTurnsMayBeRetriedExplicitlyButUnhealthyVaultsCannotSend() {
        val lease = UiaRoomUnlockLease(roomId)
        val snapshot = UiaRoomSnapshot.fromCore(lease, 0, emptyList())!!
        assertNotNull(prepareUiaRoomSend(UiaRoomState.Open(snapshot, UiaRoomWork.Failed(UiaRoomRetryable.Incomplete)), "retry"))
        assertNull(prepareUiaRoomSend(UiaRoomState.Unavailable(UiaRoomIssue.Vault), "retry"))
    }

    @Test fun validatesUtf8BeforePassingToNative() {
        val lease = UiaRoomUnlockLease(roomId)
        val state = UiaRoomState.Open(UiaRoomSnapshot.fromCore(lease, 0, emptyList())!!, UiaRoomWork.Idle)
        assertNotNull(prepareUiaRoomSend(state, "😀".repeat(2048)))
        assertNull(prepareUiaRoomSend(state, "😀".repeat(2049)))
        assertNull(prepareUiaRoomSend(state, "\uD800"))
        assertNull(prepareUiaRoomSend(state, "private\u0000message"))
        assertNull(prepareUiaRoomSend(state, " \r\n\t"))
    }

    @Test fun malformedCoreSnapshotIsNotTreatedLikeAnEmptyRoom() {
        val lease = UiaRoomUnlockLease(roomId)
        val source = mutableListOf(UiaCommittedPair("first question", "first answer"))
        assertNull(UiaRoomSnapshot.fromCore(lease, 2, source))
        val snapshot = UiaRoomSnapshot.fromCore(lease, 1, source)!!
        source.clear()
        assertEquals(1, snapshot.pairs.size)
        assertNull(UiaRoomSnapshot.fromCore(lease, 1, listOf(UiaCommittedPair("valid", ""))))
        val maxPair = UiaCommittedPair("x".repeat(8192), "y".repeat(16384))
        assertNull(UiaRoomSnapshot.fromCore(lease, 11, List(11) { maxPair }))
    }

    @Test fun theNextPartIsNeededExactlyWhenALongestTurnNoLongerFits() {
        val lease = UiaRoomUnlockLease(roomId)
        fun needs(count: Int, pair: UiaCommittedPair) =
            UiaRoomSnapshot.fromCore(lease, count.toLong(), List(count) { pair })!!.needsNextPart
        val small = UiaCommittedPair("question", "answer")
        assertFalse(needs(0, small))
        assertFalse(needs(127, small))
        assertTrue(needs(128, small))
        val largest = UiaCommittedPair("x".repeat(8192), "y".repeat(16384))
        assertFalse(needs(9, largest))
        assertTrue(needs(10, largest))
    }

    @Test fun aSnapshotKnowsItsPart() {
        val lease = UiaRoomUnlockLease(roomId)
        assertEquals(0, UiaRoomSnapshot.fromCore(lease, 0, emptyList())!!.segment)
        assertEquals(4, UiaRoomSnapshot.fromCore(lease, 0, emptyList(), 4)!!.segment)
        assertNull(UiaRoomSnapshot.fromCore(lease, 0, emptyList(), -1))
    }

    @Test fun onlyPartsOfOneUnlockShareIt() {
        val old = UiaRoomUnlockLease(roomId)
        assertSame(old.unlock, UiaRoomUnlockLease(roomId, old.unlock).unlock)
        assertNotSame(old.unlock, UiaRoomUnlockLease(roomId).unlock)
    }

    @Test fun aPhotoDraftFollowsOnlyTheSameUnlockWithAnOpenLibrary() {
        val old = UiaRoomUnlockLease(roomId)
        val image = UiaRoomImageDraft(
            old, 7L,
            PrivateLibraryAssistantImage(
                PrivateLibraryLease(), VaultPinScope(UUID(1L, 2L), 1L), 1uL,
                PrivateLibraryId.fromNative("0123456789abcdef0123456789abcdef")!!, "Foto",
            ),
        )
        fun snapshot(lease: UiaRoomUnlockLease) = UiaRoomSnapshot.fromCore(lease, 0, emptyList(), 1)!!
        val next = snapshot(UiaRoomUnlockLease(roomId, old.unlock))
        assertSame(image, rebindRoomImage(image, snapshot(old), libraryActive = false))
        assertNull(rebindRoomImage(image, next, libraryActive = false))
        assertNull(rebindRoomImage(image, snapshot(UiaRoomUnlockLease(roomId)), libraryActive = true))
        val bound = rebindRoomImage(image, next, libraryActive = true)!!
        assertSame(image.selection, bound.selection)
        assertTrue(bound.isFor(UiaRoomState.Open(next, UiaRoomWork.Idle)))
        assertFalse(image.isFor(UiaRoomState.Open(next, UiaRoomWork.Idle)))
    }

    @Test fun nothingIsSentWhileContinuing() {
        val snapshot = UiaRoomSnapshot.fromCore(UiaRoomUnlockLease(roomId), 0, emptyList())!!
        val request = prepareUiaRoomSend(UiaRoomState.Open(snapshot, UiaRoomWork.Idle), "hello")!!
        val continuing = UiaRoomState.Open(snapshot, UiaRoomWork.Continuing)
        assertFalse(continuing.permitsSend)
        assertNull(prepareUiaRoomSend(continuing, "hello"))
        assertFalse(request.isFor(continuing))
    }

    private fun choice(selection: String, approved: Boolean, onDevice: Boolean = false) = UiaModelChoice(
        selection = selection, onDevice = onDevice, providerName = if (onDevice) "" else "api (example.org)",
        destination = if (onDevice) "" else "digest", approved = approved, effort = null,
    )

    @Test fun theShownModelIsTheOneThatIsSent() {
        val provider = localUiaModelState(choice("api/vendor/model", approved = true), activeLocal = "active")
        assertTrue(provider.sendable)
        assertEquals("api/vendor/model", provider.sentModel)
        assertEquals("api (example.org)", (provider.destination as UiaRoomDestination.Provider).name)

        val local = localUiaModelState(choice("local-gguf/one", approved = true, onDevice = true), activeLocal = null)
        assertEquals("local-gguf/one", local.sentModel)
        assertSame(UiaRoomDestination.OnDevice, local.destination)

        val active = localUiaModelState(null, activeLocal = "active")
        assertEquals("active", (active as LocalUiaModelState.ActiveLocal).model)
        assertTrue(active.sendable)
        assertNull("the active model is sent without a model field", active.sentModel)
        assertSame(UiaRoomDestination.OnDevice, active.destination)
    }

    @Test fun anUnapprovedModelNeverFallsBackToTheActiveOne() {
        val outdated = localUiaModelState(choice("api/one", approved = false), activeLocal = "active")
        assertTrue((outdated as LocalUiaModelState.NeedsChoice).outdated)
        assertEquals("api/one", outdated.pending?.selection)
        assertNull(choice("api/one", approved = true).pendingRoomApproval())
        assertNull(choice("api/one", approved = false).copy(destination = "").pendingRoomApproval())
        assertNull(choice("local-gguf/one", approved = false, onDevice = true).pendingRoomApproval())
        for (none in listOf(null, "")) {
            assertFalse((localUiaModelState(null, none) as LocalUiaModelState.NeedsChoice).outdated)
        }
        for (state in listOf(outdated, LocalUiaModelState.Loading, LocalUiaModelState.Failed)) {
            assertFalse(state.sendable)
            assertNull(state.sentModel)
        }
        assertSame(UiaRoomDestination.NotChosen, outdated.destination)
        assertSame(UiaRoomDestination.Unknown, LocalUiaModelState.Failed.destination)
    }
}
