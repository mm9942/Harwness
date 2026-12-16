package dev.harw.mobile

import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.ConnectionRoute
import uniffi.harw_mobile_ffi.MobilePersonalUiaActivityKind
import uniffi.harw_mobile_ffi.MobilePersonalUiaActivityState
import uniffi.harw_mobile_ffi.MobilePersonalUiaActivityStatus
import uniffi.harw_mobile_ffi.MobilePersonalUiaWorkDriverObservation
import uniffi.harw_mobile_ffi.ServerProfile

class PersonalUiaSourceTest {
    private val profile = ServerProfile(
        version = 1u,
        label = "Gateway",
        serverNodeId = "coordinator",
        serverPublicKeyHex = "pin-fixture",
        onion = "example.onion:443",
    )
    private val selection = SavedSessionProfile("source", "fixture")
    private val online = WorkspaceState(
        profile = profile,
        profileCatalog = SessionProfileCatalog(listOf(selection), selection.id),
        deviceNodeId = "phone",
        setupPending = false,
        phase = ConnectionPhase.CONNECTED,
        activeRoute = ConnectionRoute.ONION,
        generation = 7L,
    )

    @Test
    fun presentationSourceTracksOnlyTheCurrentPinnedVisit() {
        val expected = PersonalUiaSource(profile, SessionProfileVisit("source", 0), 7L, "phone")
        assertEquals(expected, personalUiaSource(online))
        assertNotEquals(expected, personalUiaSource(online.copy(generation = 8L)))
        assertNotEquals(expected, personalUiaSource(online.copy(sessionResetEpoch = 1L)))
        assertNotEquals(expected, personalUiaSource(online.copy(deviceNodeId = "replacement")))
        assertNotEquals(expected, personalUiaSource(online.copy(profile = profile.copy(serverPublicKeyHex = "other"))))
        assertNull(personalUiaSource(online.copy(activeRoute = ConnectionRoute.DIRECT)))
        assertNull(personalUiaSource(online.copy(phase = ConnectionPhase.REVOKED)))
        assertNull(personalUiaSource(online.copy(forgetting = true)))
        assertNull(personalUiaSource(online.copy(stopping = true)))
        assertNull(personalUiaSource(online.copy(local = true)))
    }

    @Test
    fun workFileBehindPinNeedsUnlockAndCanOnlyBeClaimedOnceAcrossRotation() {
        val source = requireNotNull(personalUiaSource(online))
        val slot = Any()
        val receipt = Any()
        val picker = PersonalUiaDocumentPicker<Any, String>()
        assertTrue(picker.begin(source, slot, receipt))
        assertFalse(picker.begin(source, slot, Any()))
        picker.finish("file") { it.matches(source, slot, receipt) }
        val ticket = requireNotNull(picker.request)
        assertNull(ticket.claim(unlocked = false))
        picker.finish("replacement") { error("Already delivered") }
        assertEquals("file", ticket.claim(unlocked = true))
        assertNull(ticket.claim(unlocked = true))
        picker.clear(ticket)
        assertNull(picker.request)
        val restarted = PersonalUiaDocumentPicker<Any, String>()
        restarted.finish("late") { error("No request survives process death") }
        assertNull(restarted.request)
    }

    @Test
    fun workFileRejectsChangedSourceSlotOrReceiptAndLateCleanup() {
        val source = requireNotNull(personalUiaSource(online))
        val slot = Any()
        val receipt = Any()
        val picker = PersonalUiaDocumentPicker<Any, String>()
        for (next in listOf(
            source.copy(generation = 8L), source.copy(deviceNodeId = "new"),
            source.copy(profileVisit = SessionProfileVisit("other", 0)),
            source.copy(profile = profile.copy(serverPublicKeyHex = "other")), null,
        )) {
            assertTrue(picker.begin(source, slot, receipt))
            picker.finish("file") { it.matches(next, slot, receipt) }
            assertNull(picker.request)
        }
        assertTrue(picker.begin(source, slot, receipt))
        val old = requireNotNull(picker.request)
        assertFalse(old.matches(source, Any(), receipt))
        assertFalse(old.matches(source, slot, Any()))
        picker.finish(null) { error("Picker cancelled") }
        assertTrue(picker.begin(source, slot, receipt))
        picker.clear(old)
        picker.finish("new") { it.matches(source, slot, receipt) }
        assertEquals("new", picker.request?.claim(unlocked = true))
    }

    @Test
    fun unresolvedSendBlocksLateWorkFileUntilCancelledOrRejected() = runBlocking {
        val source = requireNotNull(personalUiaSource(online))
        val slot = Any()
        val previous = Any()
        val picker = PersonalUiaDocumentPicker<Any, String>()
        var pending = false
        fun current() = personalUiaWorkReceiptCurrent(previous, previous, pending)
        assertTrue(current())
        assertTrue(picker.begin(source, slot, previous))
        pending = true
        picker.finish("file") { it.matches(source, slot, previous) && current() }
        assertNull(picker.request)
        assertFalse(writeWorkReference(byteArrayOf(1), { current() }) { error("Unresolved send") })
        // A send refused or cancelled before dispatch never replaces the confirmed pair.
        pending = false
        assertTrue(current())
        assertNull(picker.request)
    }

    @Test
    fun completedLookupWithoutWorkReferenceRetiresBothReceipts() {
        val previous = Any()
        val confirmed = Any()
        val purged = mutableListOf<Any>()
        val latest = replacePersonalUiaWorkReceipt(previous, confirmed, hasReference = false) { purged.add(it) }
        assertNull(latest)
        assertEquals(listOf(previous, confirmed), purged)
        assertFalse(personalUiaWorkReceiptCurrent(previous, latest, pending = false))
        assertFalse(personalUiaWorkReceiptCurrent(null, latest, pending = false))
    }

    @Test
    fun confirmedWorkReferenceReplacesOnlyThePreviousReceiptAndRejectsItsPicker() {
        val source = requireNotNull(personalUiaSource(online))
        val slot = Any()
        val previous = Any()
        val confirmed = Any()
        val picker = PersonalUiaDocumentPicker<Any, String>()
        assertTrue(picker.begin(source, slot, previous))
        val purged = mutableListOf<Any>()
        val latest = replacePersonalUiaWorkReceipt(previous, confirmed, hasReference = true) { purged.add(it) }
        assertEquals(listOf(previous), purged)
        assertFalse(personalUiaWorkReceiptCurrent(previous, latest, pending = false))
        assertTrue(personalUiaWorkReceiptCurrent(confirmed, latest, pending = false))
        picker.finish("stale") { it.matches(source, slot, latest) }
        assertNull(picker.request)
    }

    @Test
    fun lockedWorkspaceNeverOpensTheFileAndRelockDuringOpenPreventsWriting() = runBlocking {
        val payload = byteArrayOf(1, 2, 3)
        val file = ByteArrayOutputStream()
        var unlocked = false
        assertFalse(writeWorkReference(payload, { unlocked }) { error("Locked") })
        unlocked = true
        assertFalse(writeWorkReference(payload, { unlocked }) {
            unlocked = false
            file
        })
        assertEquals(0, file.size())
        unlocked = true
        assertTrue(writeWorkReference(payload, { unlocked }) { file })
        assertArrayEquals(payload, file.toByteArray())
    }

    @Test
    fun receiptScopeSurvivesReconnectAndCannotFollowAnotherEnrollment() {
        val expected = PersonalUiaReceiptScope(profile, SessionProfileVisit("source", 0), "phone")
        assertEquals(expected, online.personalUiaReceiptScope())
        val disconnected = online.copy(phase = ConnectionPhase.DISCONNECTED, generation = null, activeRoute = null)
        assertEquals(expected, disconnected.personalUiaReceiptScope())
        assertEquals(expected, online.copy(generation = 8L).personalUiaReceiptScope())
        assertNotEquals(expected, online.copy(profile = profile.copy(serverPublicKeyHex = "other")).personalUiaReceiptScope())
        assertNotEquals(expected, online.copy(deviceNodeId = "replacement").personalUiaReceiptScope())
        assertNotEquals(expected, online.copy(sessionResetEpoch = 1L).personalUiaReceiptScope())
        assertNull(online.copy(phase = ConnectionPhase.REVOKED).personalUiaReceiptScope())
        assertNull(online.copy(forgetRequired = true).personalUiaReceiptScope())
    }

    private data class ActivityReference(val id: String)

    @Test
    fun optionalJobFileSurvivesOnlyInItsWindowForTheSameOriginalActivity() {
        val source = requireNotNull(personalUiaSource(online))
        val slot = Any()
        val previous = ActivityReference("job")
        val picker = PersonalUiaDocumentPicker<ActivityReference?, String>()
        picker.finish("unsolicited") { error("No request from the user") }
        assertNull(picker.request)
        assertTrue(picker.begin(source, slot, null))
        picker.finish("wrong") { it.matches(source, slot, previous) }
        assertNull(picker.request)
        assertTrue(picker.begin(source, slot, previous))
        picker.finish("stale") { it.matches(source, slot, previous.copy()) }
        assertNull(picker.request)
        assertTrue(picker.begin(source, slot, null))
        picker.finish("first") { it.matches(source, slot, null) }
        val ticket = requireNotNull(picker.request)
        assertNull(ticket.claim(unlocked = false))
        assertFalse(ticket.matches(source.copy(generation = 8L), slot, null))
        assertFalse(ticket.matches(source.copy(profileVisit = SessionProfileVisit("other", 0)), slot, null))
        assertFalse(ticket.matches(source, Any(), null))
        assertFalse(ticket.matches(source, slot, previous))
        assertEquals("first", ticket.claim(unlocked = true))
        assertNull(ticket.claim(unlocked = true))
        picker.clear(ticket)
        assertNull(ticket.document)
    }

    @Test
    fun jobImportRefusesLockedOrChangedSelectionBeforeDecodingAnyReference() = runBlocking {
        val payload = byteArrayOf(1, 2, 3)
        var current = false
        assertNull(importPersonalUiaJobDocument<Boolean>({ current }, { error("Locked") }) {
            error("Must not decode")
        })
        current = true
        assertNull(importPersonalUiaJobDocument<Boolean>({ current }, {
            current = false
            ByteArrayInputStream(payload)
        }) { error("Selection changed while opening") })
        current = true
        val switching = object : ByteArrayInputStream(payload) {
            override fun read(bytes: ByteArray, offset: Int, length: Int): Int {
                current = false
                return super.read(bytes, offset, length)
            }
        }
        assertNull(importPersonalUiaJobDocument<Boolean>({ current }, { switching }) {
            error("Activity changed while reading")
        })
        val result = importPersonalUiaJobDocument({ true }, { ByteArrayInputStream(payload) }) {
            assertArrayEquals(payload, it)
            "confirmed"
        }
        assertEquals("confirmed", result)
    }

    @Test
    fun cancellationDuringJobImportClearsTemporaryBytesAndNeverRedelivers() = runBlocking {
        val payload = byteArrayOf(1, 2, 3)
        val captured = CompletableDeferred<ByteArray>()
        var opens = 0
        val pending = launch {
            importPersonalUiaJobDocument<Boolean>({ true }, {
                opens++
                ByteArrayInputStream(payload)
            }) {
                captured.complete(it)
                awaitCancellation()
            }
        }
        val bytes = captured.await()
        pending.cancelAndJoin()
        assertTrue(pending.isCancelled)
        assertEquals(1, opens)
        assertArrayEquals(ByteArray(payload.size), bytes)
    }

    @Test
    fun compareAndSetAnchorRequiresExactSlotAndStartingReferenceIncludingAnEmptySelection() {
        val source = PersonalUiaSource(profile, SessionProfileVisit("source", 0), 7L, "phone")
        val slot = Any()
        val starting = ActivityReference("job")
        val replacement = starting.copy()
        val anchor = PersonalUiaActivityAnchor(source, slot, starting)
        assertTrue(anchor.matches(PersonalUiaActivityAnchor(source, slot, starting)))
        assertFalse(anchor.matches(PersonalUiaActivityAnchor(source, slot, replacement)))
        assertFalse(anchor.matches(PersonalUiaActivityAnchor(source, Any(), starting)))
        val empty = PersonalUiaActivityAnchor<ActivityReference>(source, slot, null)
        assertTrue(empty.matches(PersonalUiaActivityAnchor(source, slot, null)))
        assertFalse(empty.matches(PersonalUiaActivityAnchor(source, slot, replacement)))
    }

    @Test
    fun activityResultDisappearsOnDisconnectOrSelectionChangeAndShowsAfterItsOwnRefresh() {
        val source = PersonalUiaSource(profile, SessionProfileVisit("source", 0), 7L, "phone")
        val slot = Any()
        val old = PersonalUiaActivityAnchor(source, slot, ActivityReference("job"))
        val renewedReference = ActivityReference("job")
        val renewed = PersonalUiaActivityAnchor(source, slot, renewedReference)
        val state = MobilePersonalUiaActivityStatus(
            kind = MobilePersonalUiaActivityKind.WORK_DRIVER,
            state = MobilePersonalUiaActivityState.RUNNING,
            updatedAt = "2026-12-13T00:00:00Z",
            verifiedCriteria = null,
            requiresOwnerAcceptance = false,
            completionNoticeId = null,
            workDriver = MobilePersonalUiaWorkDriverObservation("a5b9c3d7e1f2", 4uL, 1uL),
        )
        assertNull(PersonalUiaActivityObservation(old, state).visible(true, renewed))
        val observed = PersonalUiaActivityObservation(renewed, state)
        assertNull(observed.visible(true, old))
        assertEquals(state, observed.visible(true, renewed))
        assertNull(observed.visible(false, renewed))
        assertNull(observed.visible(true, null))
        assertNull(observed.visible(true, PersonalUiaActivityAnchor(source, Any(), renewedReference)))
        assertNull(observed.visible(true, PersonalUiaActivityAnchor(
            source.copy(profileVisit = SessionProfileVisit("other", 1)), slot, renewedReference,
        )))
        assertNull(observed.visible(true, PersonalUiaActivityAnchor(
            source.copy(generation = 8L), slot, renewedReference,
        )))
    }

    @Test
    fun onlyACompleteVerifiedCycleOnTheCurrentSelectionCanExposeANotice() {
        val event = "42".repeat(32)
        val completed = MobilePersonalUiaActivityStatus(
            kind = MobilePersonalUiaActivityKind.INTENT_CYCLE,
            state = MobilePersonalUiaActivityState.COMPLETED,
            updatedAt = "2026-12-13T00:00:00Z",
            verifiedCriteria = 2u,
            requiresOwnerAcceptance = true,
            completionNoticeId = event,
            workDriver = null,
        )
        assertEquals(event, completed.completionNotice())
        assertNull(completed.copy(completionNoticeId = null).completionNotice())
        assertNull(completed.copy(completionNoticeId = "work-id").completionNotice())
        assertNull(completed.copy(verifiedCriteria = null).completionNotice())
        assertNull(completed.copy(verifiedCriteria = 0u).completionNotice())
        assertNull(completed.copy(verifiedCriteria = 33u).completionNotice())
        assertNull(completed.copy(requiresOwnerAcceptance = false).completionNotice())
        assertNull(completed.copy(state = MobilePersonalUiaActivityState.OUTCOME_UNKNOWN).completionNotice())
        assertNull(completed.copy(kind = MobilePersonalUiaActivityKind.WORK_DRIVER).completionNotice())
        val source = PersonalUiaSource(profile, SessionProfileVisit("source", 0), 7L, "phone")
        val slot = Any()
        val job = ActivityReference("job")
        val anchor = PersonalUiaActivityAnchor(source, slot, job)
        val result = PersonalUiaActivityObservation(anchor, completed)
        assertEquals(event, result.visible(true, anchor)?.completionNotice())
        assertNull(result.visible(false, anchor))
        assertNull(result.visible(true, PersonalUiaActivityAnchor(source.copy(deviceNodeId = "new"), slot, job)))
        assertNull(result.visible(true, PersonalUiaActivityAnchor(source, Any(), job)))
        assertNull(result.visible(true, PersonalUiaActivityAnchor(source, slot, job.copy())))
    }

    @Test
    fun activityReferenceImportPreservesBytesAndRefusesEmptyOrOversizeDocuments() {
        val selected = ByteArray(4096) { it.toByte() }
        assertArrayEquals(selected, readPersonalUiaActivityReference(ByteArrayInputStream(selected)))
        assertThrows(IllegalArgumentException::class.java) {
            readPersonalUiaActivityReference(ByteArrayInputStream(byteArrayOf()))
        }
        assertThrows(IllegalArgumentException::class.java) {
            readPersonalUiaActivityReference(ByteArrayInputStream(ByteArray(4097)))
        }
    }
}
