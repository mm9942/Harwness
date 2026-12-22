package dev.harw.mobile

import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.UUID
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import kotlinx.coroutines.flow.filterIsInstance
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.Assert.*
import org.junit.Test

class UiaRoomChatConnectionTest {
    private val room = UiaRoomId.parse("uia-local-v1:0123456789abcdef0123456789abcdef")!!
    private val other = UiaRoomId.parse("uia-local-v1:1123456789abcdef0123456789abcdef")!!

    @Test fun selectedModelIsPassedToTheReservedPrivateTurn() = runBlocking {
        val routed = kotlinx.coroutines.CompletableDeferred<Triple<Long, String, String>>()
        val port = object : UiaNativeChat {
            override fun snapshot() = UiaNativeRead.Snapshot(room, 0L, emptyList())
            override fun reserve(attempt: Long) = true
            override fun run(attempt: Long, revision: Long, text: String) = error("unexpected default model")
            override fun runSelected(
                attempt: Long, revision: Long, text: String, image: PrivateLibraryAssistantImage?, modelId: String,
            ): Long {
                routed.complete(Triple(revision, text, modelId))
                return -6L
            }
            override fun cancel(attempt: Long) = false
        }
        val connection = UiaRoomChatConnection(port)
        try {
            val initial = withTimeout(3000) { connection.states.filterIsInstance<UiaRoomState.Open>().first() }
            val request = checkNotNull(prepareUiaRoomSend(initial, "Hallo"))
            assertTrue(connection.submit(request, modelId = "local-gguf"))
            assertEquals(Triple(0L, "Hallo", "local-gguf"), withTimeout(3000) { routed.await() })
        } finally {
            connection.onRevoked()
        }
    }

    @Test fun relockSuppressesLateSuccessfulModelAndReload() = runBlocking {
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
        val returned = CountDownLatch(1)
        val snapshots = AtomicInteger()
        val port = object : UiaNativeChat {
            override fun snapshot(): UiaNativeRead {
                snapshots.incrementAndGet()
                return UiaNativeRead.Snapshot(room, 0L, emptyList())
            }
            override fun reserve(attempt: Long) = true
            override fun run(attempt: Long, revision: Long, text: String): Long {
                entered.countDown()
                check(release.await(3, TimeUnit.SECONDS))
                returned.countDown()
                return 1L
            }
            override fun cancel(attempt: Long) = false
        }
        val connection = UiaRoomChatConnection(port)
        try {
            val initial = withTimeout(3000) { connection.states.filterIsInstance<UiaRoomState.Open>().first() }
            assertTrue(connection.submit(prepareUiaRoomSend(initial, "private draft")!!))
            assertTrue(entered.await(3, TimeUnit.SECONDS))
            connection.onRevoked()
            release.countDown()
            assertTrue(returned.await(3, TimeUnit.SECONDS))
            assertSame(UiaRoomState.Locked, connection.states.value)
            assertEquals(1, snapshots.get())
            assertFalse(connection.submit(prepareUiaRoomSend(initial, "old lease")!!))
        } finally {
            release.countDown()
            connection.onRevoked()
        }
    }

    @Test fun laterSnapshotCannotSwitchRoomIdentity() = runBlocking {
        val reads = AtomicInteger()
        val port = object : UiaNativeChat {
            override fun snapshot() = if (reads.getAndIncrement() == 0) UiaNativeRead.Snapshot(room, 0L, emptyList())
            else UiaNativeRead.Snapshot(other, 1L, listOf(UiaCommittedPair("other","private")))
            override fun reserve(attempt: Long) = false
            override fun run(attempt: Long, revision: Long, text: String) = -1L
            override fun cancel(attempt: Long) = false
        }
        val connection = UiaRoomChatConnection(port)
        try {
            withTimeout(3000) { connection.states.filterIsInstance<UiaRoomState.Open>().first() }
            connection.reload()
            val result = withTimeout(3000) { connection.states.filterIsInstance<UiaRoomState.Unavailable>().first() }
            assertEquals(UiaRoomIssue.Vault, result.issue)
        } finally { connection.onRevoked() }
    }

    /** A UIA room with scripted answers. Every native call is recorded in order. */
    private open inner class UiaPort(
        private val current: () -> Long = { 0L },
        private val read: (Int) -> UiaNativeRead = { UiaNativeRead.Snapshot(room, 0L, emptyList()) },
        private val result: Long = -6L,
        private val next: () -> Long = { -2L },
        private val part: (Int) -> UiaNativeRead = { UiaNativeRead.Failure(-2L) },
    ) : UiaNativeChat {
        val calls = CopyOnWriteArrayList<String>()
        fun count(name: String) = calls.count { it == name }
        override fun snapshot(): UiaNativeRead {
            calls.add("snapshot")
            return read(count("snapshot"))
        }
        override fun segment(): Long {
            calls.add("segment")
            return current()
        }
        override fun readSegment(segment: Int): UiaNativeRead {
            calls.add("part")
            return part(segment)
        }
        override fun continueRoom(expectedSegment: Int): Long {
            calls.add("continue")
            return next()
        }
        override fun reserve(attempt: Long) = true
        override fun run(attempt: Long, revision: Long, text: String): Long {
            calls.add("run")
            return result
        }
        override fun cancel(attempt: Long) = false
    }

    private open inner class FakeSession(
        private val port: UiaNativeChat, private val select: (String) -> Long = { 1L },
    ) : UiaRoomChatSession {
        val steps = CopyOnWriteArrayList<String>()
        var opened: UiaRoomChatConnection? = null
        override val scope = VaultPinScope(UUID(1L, 2L), 1L)
        override fun revoke() { opened?.onRevoked() }
        override fun selectUia(uiaId: String): Long {
            steps.add("select $uiaId")
            return select(uiaId)
        }
        override fun chat(): UiaRoomChatConnection {
            steps.add("chat")
            return UiaRoomChatConnection(port, uiaRoom = true).also { opened = it }
        }
    }

    private suspend fun UiaRoomChatConnection.awaitOpen(
        matching: (UiaRoomState.Open) -> Boolean = { true },
    ): UiaRoomState.Open = withTimeout(3000) { states.filterIsInstance<UiaRoomState.Open>().first { matching(it) } }

    private suspend fun UiaRoomChatConnection.awaitIssue(issue: UiaRoomRetryable): UiaRoomState.Open =
        awaitOpen { it.work == UiaRoomWork.Failed(issue) }

    @Test fun theChosenUiaIsSelectedBeforeTheFirstSnapshot() = runBlocking {
        val port = UiaPort()
        val session = FakeSession(port) {
            port.calls.add("select $it")
            1L
        }
        try {
            // Neither the session nor another purpose of the PIN selects anything.
            for (access in VaultAccess.entries.filter { it != VaultAccess.Vault }) {
                assertSame(UiaRoomEntry.Missing, enterUiaRoom(session, access, "agent@1"))
            }
            assertTrue(session.steps.isEmpty())
            val entry = enterUiaRoom(session, VaultAccess.Vault, "agent@1") as UiaRoomEntry.Opened
            entry.chat.awaitOpen()
            assertEquals(listOf("select agent@1", "chat"), session.steps)
            assertEquals(listOf("select agent@1", "snapshot", "segment"), port.calls)
        } finally { session.revoke() }
    }

    @Test fun aRefusedOrFailingSelectionNeverOpensTheAnonymousRoom() {
        fun refused(code: Long, select: (String) -> Long) {
            val port = UiaPort()
            val session = FakeSession(port, select)
            val entry = enterUiaRoom(session, VaultAccess.Vault, "agent@1")
            assertEquals(code, (entry as UiaRoomEntry.Refused).code)
            assertEquals(listOf("select agent@1"), session.steps)
            assertTrue(port.calls.isEmpty())
        }
        refused(-14L) { -14L }
        refused(0L) { 0L }
        refused(-1L) { -1L }
        refused(-2L) { throw UnsatisfiedLinkError() }
        refused(-2L) { throw IllegalStateException() }
        assertSame(UiaRoomEntry.Missing, enterUiaRoom(null, VaultAccess.Vault, "agent@1"))
    }

    @Test fun withoutAUiaNothingIsSelected() {
        val session = FakeSession(UiaPort())
        try {
            assertTrue(enterUiaRoom(session, VaultAccess.Vault, null) is UiaRoomEntry.Opened)
            assertEquals(listOf("chat"), session.steps)
        } finally { session.revoke() }
    }

    @Test fun unsentTurnsKeepTheRoomOpenAndRunOnce() = runBlocking {
        val expected = mapOf(
            -4L to UiaRoomRetryable.ModelChoice, -15L to UiaRoomRetryable.ModelChoice,
            -14L to UiaRoomRetryable.UiaMissing, -16L to UiaRoomRetryable.PartFull,
        )
        for ((code, issue) in expected) {
            val port = UiaPort(result = code)
            val connection = UiaRoomChatConnection(port, uiaRoom = true)
            try {
                val initial = connection.awaitOpen()
                assertTrue(connection.submit(prepareUiaRoomSend(initial, "Hallo")!!))
                assertSame(initial.snapshot, connection.awaitIssue(issue).snapshot)
                assertEquals(1, port.count("run"))
                assertEquals(1, port.count("snapshot"))
            } finally { connection.onRevoked() }
        }
    }

    @Test fun theAnonymousRoomKeepsItsResultCodesAndHasNoParts() = runBlocking {
        for ((code, issue) in mapOf(-4L to UiaRoomIssue.LocalModel, -15L to UiaRoomIssue.Reconciliation)) {
            val port = UiaPort(result = code)
            val connection = UiaRoomChatConnection(port)
            try {
                val initial = connection.awaitOpen()
                assertFalse(connection.continueRoom(0))
                assertTrue(connection.submit(prepareUiaRoomSend(initial, "Hallo")!!))
                val state = withTimeout(3000) { connection.states.filterIsInstance<UiaRoomState.Unavailable>().first() }
                assertEquals(issue, state.issue)
                assertEquals(0, port.count("segment"))
            } finally { connection.onRevoked() }
        }
    }

    @Test fun anUnreadablePartNumberDoesNotOpenTheRoom() = runBlocking {
        val connection = UiaRoomChatConnection(UiaPort(current = { -2L }), uiaRoom = true)
        try {
            val state = withTimeout(3000) { connection.states.filterIsInstance<UiaRoomState.Unavailable>().first() }
            assertEquals(UiaRoomIssue.Vault, state.issue)
        } finally { connection.onRevoked() }
    }

    @Test fun aReloadCannotChangeTheIdOfAUiaRoom() = runBlocking {
        val port = UiaPort(read = { UiaNativeRead.Snapshot(if (it == 1) room else other, 0L, emptyList()) })
        val connection = UiaRoomChatConnection(port, uiaRoom = true)
        try {
            connection.awaitOpen()
            connection.reload()
            val state = withTimeout(3000) { connection.states.filterIsInstance<UiaRoomState.Unavailable>().first() }
            assertEquals(UiaRoomIssue.Vault, state.issue)
        } finally { connection.onRevoked() }
    }

    /** First the old room with one turn, then the empty next part. */
    private fun parts(call: Int): UiaNativeRead =
        if (call == 1) UiaNativeRead.Snapshot(room, 1L, listOf(UiaCommittedPair("Frage", "Antwort")))
        else UiaNativeRead.Snapshot(other, 0L, emptyList())

    @Test fun continuingOpensTheNextPartUnderTheSameUnlock() = runBlocking {
        val port = UiaPort(current = { 2L }, read = ::parts, next = { 3L })
        val connection = UiaRoomChatConnection(port, uiaRoom = true)
        try {
            val old = connection.awaitOpen().snapshot
            assertEquals(2, old.segment)
            assertFalse(connection.continueRoom(1))
            assertTrue(connection.continueRoom(2))
            val new = connection.awaitOpen { it.snapshot.segment == 3 }
            assertSame(UiaRoomWork.Idle, new.work)
            assertEquals(0L, new.snapshot.revision)
            assertEquals(other, new.snapshot.lease.roomId)
            assertNotSame(old.lease, new.snapshot.lease)
            assertSame(old.lease.unlock, new.snapshot.lease.unlock)
            assertEquals(1, port.count("continue"))
        } finally { connection.onRevoked() }
    }

    @Test fun anUnclearContinueIsSettledByReadingOnly() = runBlocking {
        val segment = AtomicInteger(0)
        val port = UiaPort(current = { segment.get().toLong() }, read = ::parts, next = {
            segment.set(1)
            throw IllegalStateException()
        })
        val connection = UiaRoomChatConnection(port, uiaRoom = true)
        try {
            connection.awaitOpen()
            assertTrue(connection.continueRoom(0))
            assertEquals(other, connection.awaitOpen { it.snapshot.segment == 1 }.snapshot.lease.roomId)
            assertEquals(1, port.count("continue"))
        } finally { connection.onRevoked() }
    }

    @Test fun anEarlierUnclearContinueIsNotRepeated() = runBlocking {
        // Load, before the native call, and after it.
        val segments = listOf(0L, 0L, -2L, 1L)
        val reads = AtomicInteger()
        val port = UiaPort(current = { segments[reads.getAndIncrement()] }, read = ::parts, next = { -8L })
        val connection = UiaRoomChatConnection(port, uiaRoom = true)
        try {
            connection.awaitOpen()
            assertTrue(connection.continueRoom(0))
            connection.awaitIssue(UiaRoomRetryable.ContinueUnknown)
            assertTrue(connection.continueRoom(0))
            connection.awaitOpen { it.snapshot.segment == 1 }
            assertEquals(1, port.count("continue"))
        } finally { connection.onRevoked() }
    }

    @Test fun aFailedContinueKeepsTheOldPart() = runBlocking {
        val port = UiaPort(next = { -9L })
        val connection = UiaRoomChatConnection(port, uiaRoom = true)
        try {
            val old = connection.awaitOpen().snapshot
            assertTrue(connection.continueRoom(0))
            assertSame(old, connection.awaitIssue(UiaRoomRetryable.ContinueFailed).snapshot)
            assertEquals(1, port.count("continue"))
            assertEquals(1, port.count("snapshot"))
        } finally { connection.onRevoked() }
    }

    @Test fun continuingIsRefusedDuringAnAttempt() = runBlocking {
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
        val port = object : UiaPort() {
            override fun run(attempt: Long, revision: Long, text: String): Long {
                entered.countDown()
                check(release.await(3, TimeUnit.SECONDS))
                return -6L
            }
        }
        val connection = UiaRoomChatConnection(port, uiaRoom = true)
        try {
            assertTrue(connection.submit(prepareUiaRoomSend(connection.awaitOpen(), "Hallo")!!))
            assertTrue(entered.await(3, TimeUnit.SECONDS))
            assertFalse(connection.continueRoom(0))
            assertEquals(0, port.count("continue"))
        } finally {
            release.countDown()
            connection.onRevoked()
        }
    }

    @Test fun lockingDuringContinueStaysLocked() = runBlocking {
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
        val returned = CountDownLatch(1)
        val port = UiaPort(read = ::parts, next = {
            entered.countDown()
            check(release.await(3, TimeUnit.SECONDS))
            returned.countDown()
            1L
        })
        val connection = UiaRoomChatConnection(port, uiaRoom = true)
        try {
            val initial = connection.awaitOpen()
            assertTrue(connection.continueRoom(0))
            assertTrue(entered.await(3, TimeUnit.SECONDS))
            // Neither a send nor a reload may pass a running continue.
            assertFalse(connection.submit(prepareUiaRoomSend(initial, "Hallo")!!))
            connection.reload()
            assertSame(UiaRoomWork.Continuing, (connection.states.value as UiaRoomState.Open).work)
            connection.onRevoked()
            release.countDown()
            assertTrue(returned.await(3, TimeUnit.SECONDS))
            assertSame(UiaRoomState.Locked, connection.states.value)
        } finally {
            release.countDown()
            connection.onRevoked()
        }
    }

    @Test fun earlierPartsAreReadOnlyAndBelongToTheShownLease() = runBlocking {
        val photo = UiaCommittedPair("Frage", "Antwort", hasLibraryImage = true, canPreviewLibraryImage = true)
        val port = UiaPort(current = { 2L }, part = { segment ->
            if (segment == 0) UiaNativeRead.Snapshot(other, 1L, listOf(photo))
            else UiaNativeRead.Snapshot(room, 0L, emptyList())
        })
        val connection = UiaRoomChatConnection(port, uiaRoom = true)
        try {
            val lease = connection.awaitOpen().snapshot.lease
            val pair = connection.earlierPart(lease, 0)!!.single()
            assertEquals("Frage", pair.user)
            assertTrue(pair.hasLibraryImage)
            assertFalse(pair.canPreviewLibraryImage)
            assertNull("current room as an earlier part", connection.earlierPart(lease, 1))
            assertEquals(2, port.count("part"))
            for (segment in listOf(-1, 2, 3)) assertNull(connection.earlierPart(lease, segment))
            assertNull(connection.earlierPart(UiaRoomUnlockLease(room), 0))
            connection.onRevoked()
            assertNull(connection.earlierPart(lease, 0))
            assertEquals(2, port.count("part"))
        } finally { connection.onRevoked() }
    }

    private fun committed(vararg texts: String, prior: UiaPriorAttempt = UiaPriorAttempt.None) =
        UiaNativeRead.Snapshot(room, texts.size.toLong(), texts.map { UiaCommittedPair(it, "Antwort") }, prior)

    private fun UiaRoomChatConnection.sendNext(): Boolean {
        val (id, request) = checkNotNull(nextFollowUp())
        return submit(request, followUp = id)
    }

    @Test fun theNextMessageUsesTheRevisionAfterTheReply() = runBlocking {
        val revisions = CopyOnWriteArrayList<Long>()
        val port = object : UiaPort(read = {
            when (it) {
                1 -> committed()
                2 -> committed("eins")
                else -> committed("eins", "zwei")
            }
        }) {
            override fun run(attempt: Long, revision: Long, text: String): Long {
                revisions.add(revision)
                return 1L
            }
        }
        val connection = UiaRoomChatConnection(port)
        try {
            val initial = connection.awaitOpen()
            assertTrue(connection.submit(prepareUiaRoomSend(initial, "eins")!!))
            assertTrue(connection.enqueueFollowUp(" zwei "))
            connection.awaitOpen { it.snapshot.revision == 1L && it.work === UiaRoomWork.Idle }
            assertTrue(connection.sendNext())
            connection.awaitOpen { it.snapshot.revision == 2L }
            withTimeout(3000) { connection.followUps.first { it.isEmpty() } }
            assertEquals(listOf(0L, 1L), revisions)
        } finally { connection.onRevoked() }
    }

    @Test fun aFailedMessagePausesWhatWasWrittenAfterIt() = runBlocking {
        val release = CountDownLatch(1)
        val port = object : UiaPort() {
            override fun run(attempt: Long, revision: Long, text: String): Long {
                check(release.await(3, TimeUnit.SECONDS))
                return -6L
            }
        }
        val connection = UiaRoomChatConnection(port)
        try {
            assertTrue(connection.submit(prepareUiaRoomSend(connection.awaitOpen(), "eins")!!))
            assertTrue(connection.enqueueFollowUp("zwei"))
            assertNull("a reply is running", connection.nextFollowUp())
            release.countDown()
            val failed = connection.awaitOpen { it.work is UiaRoomWork.Failed }
            assertEquals(FollowUpState.Paused, connection.followUps.value.single().state)
            connection.dismissIssue(failed.snapshot.lease, failed.work as UiaRoomWork.Failed)
            assertNull(connection.nextFollowUp())
            connection.resumeFollowUps()
            assertEquals("zwei", connection.nextFollowUp()?.second?.text)
        } finally {
            release.countDown()
            connection.onRevoked()
        }
    }

    @Test fun anUnclearMessageIsSettledByReadingOnly() = runBlocking {
        for (arrived in listOf(false, true)) {
            val port = UiaPort(result = -8L, read = {
                if (it == 1) committed()
                else if (arrived) committed("eins")
                else committed(prior = UiaPriorAttempt.Interrupted)
            })
            val connection = UiaRoomChatConnection(port)
            try {
                connection.awaitOpen()
                assertTrue(connection.enqueueFollowUp("eins"))
                assertTrue(connection.sendNext())
                withTimeout(3000) { connection.followUps.first { it.single().state == FollowUpState.Uncertain } }
                assertNull(connection.nextFollowUp())
                withTimeout(3000) { connection.states.filterIsInstance<UiaRoomState.Unavailable>().first() }
                connection.reload()
                connection.awaitOpen()
                assertEquals(if (arrived) emptyList() else listOf(FollowUpState.Paused), connection.followUps.value.map { it.state })
                assertEquals(1, port.count("run"))
            } finally { connection.onRevoked() }
        }
    }

    @Test fun lockingErasesTheNextMessages() = runBlocking {
        for (parked in listOf(false, true)) {
            val connection = UiaRoomChatConnection(UiaPort())
            try {
                connection.awaitOpen()
                assertTrue(connection.enqueueFollowUp("eins"))
                assertNotNull(connection.nextFollowUp())
                connection.onRevoked(parked)
                assertTrue(connection.followUps.value.isEmpty())
                assertNull(connection.nextFollowUp())
                assertFalse(connection.enqueueFollowUp("zwei"))
            } finally { connection.onRevoked() }
        }
    }

    @Test fun aStopTellsWhetherItTookEffect() = runBlocking {
        for (stops in listOf(true, false)) {
            val entered = CountDownLatch(1)
            val release = CountDownLatch(1)
            val port = object : UiaPort() {
                override fun run(attempt: Long, revision: Long, text: String): Long {
                    entered.countDown()
                    check(release.await(3, TimeUnit.SECONDS))
                    return -7L
                }
                override fun cancel(attempt: Long) = stops
            }
            val connection = UiaRoomChatConnection(port)
            try {
                assertTrue(connection.submit(prepareUiaRoomSend(connection.awaitOpen(), "eins")!!))
                assertTrue(entered.await(3, TimeUnit.SECONDS))
                assertTrue(connection.enqueueFollowUp("zwei"))
                assertEquals(stops, connection.cancel(prepareUiaRoomCancel(connection.states.value)!!))
                val expected = if (stops) FollowUpState.Paused else FollowUpState.Waiting
                assertEquals(expected, connection.followUps.value.single().state)
            } finally {
                release.countDown()
                connection.onRevoked()
            }
        }
    }

    @Test fun aFullPartHoldsTheNextMessageUntilTheNewPart() = runBlocking {
        val texts = Array(128) { "Frage $it" }
        val port = UiaPort(
            read = { if (it == 1) committed(*texts) else UiaNativeRead.Snapshot(other, 0L, emptyList()) },
            next = { 1L },
        )
        val connection = UiaRoomChatConnection(port, uiaRoom = true)
        try {
            assertTrue(connection.awaitOpen().snapshot.needsNextPart)
            assertTrue(connection.enqueueFollowUp("weiter"))
            assertNull(connection.nextFollowUp())
            assertTrue(connection.continueRoom(0))
            val new = connection.awaitOpen { it.snapshot.segment == 1 }
            val request = connection.nextFollowUp()!!.second
            assertSame(new.snapshot.lease, request.lease)
            assertEquals(0L, request.expectedRevision)
        } finally { connection.onRevoked() }
    }

    private fun entryId(number: Int) = number.toString(16).padStart(32, '0')

    private fun note(number: Int, text: String = "x", remindAtMs: Long? = null) =
        LocalUiaBookEntry(entryId(number), LocalUiaBookKind.Note, text, 5L, remindAtMs)

    private fun memory(number: Int, text: String) =
        LocalUiaBookEntry(entryId(number), LocalUiaBookKind.Memory, text, 5L, null)

    private fun bookFrame(): ByteBuffer = ByteBuffer.allocate(LocalUiaBookFrameBytes)

    private fun encodes(vararg entries: LocalUiaBookEntry): Boolean =
        encodeLocalUiaBook(bookFrame(), 1L, 1, entries.toList()) != null

    @Test fun aBookSurvivesItsFrame() {
        val entries = listOf(
            LocalUiaBookEntry("0123456789abcdef0123456789abcdef", LocalUiaBookKind.Memory, " Käse, Öl & 😀 \n", 0L, null),
            note(2, "Zahnarzt für Jürgen", 1_800_000_000_000L),
        )
        val frame = bookFrame()
        val length = encodeLocalUiaBook(frame, 9L, 3, entries)!!
        assertEquals(3, frame.order(ByteOrder.BIG_ENDIAN).getInt(8))
        val book = decodeLocalUiaBook(frame, length)!!
        assertEquals(9L, book.revision)
        assertEquals(entries, book.entries)
        assertEquals(14, encodeLocalUiaBook(frame, 1L, 1, emptyList()))
        assertTrue(decodeLocalUiaBook(frame, 14)!!.entries.isEmpty())
    }

    @Test fun everyBookLimitHoldsExactlyAtItsEdge() {
        // Bytes count, not characters.
        assertTrue(encodes(note(1, "ä".repeat(2048))))
        assertFalse(encodes(note(1, "ä".repeat(2048) + "x")))
        assertFalse(encodes(note(1, "")))
        assertTrue(encodes(memory(1, "x".repeat(4096)), memory(2, "x".repeat(4096)), note(3)))
        assertFalse(encodes(memory(1, "x".repeat(4096)), memory(2, "x".repeat(4096)), memory(3, "x")))
        assertTrue(encodes(*Array(128) { note(it + 1) }))
        assertFalse(encodes(*Array(129) { note(it + 1) }))
        assertTrue(encodes(*Array(64) { note(it + 1, remindAtMs = 1L) }))
        assertFalse(encodes(*Array(65) { note(it + 1, remindAtMs = 1L) }))
        assertFalse(encodes(note(1, remindAtMs = 0L)))
        assertFalse(encodes(LocalUiaBookEntry(entryId(1), LocalUiaBookKind.Memory, "x", 5L, 1L)))
        assertFalse(encodes(LocalUiaBookEntry(entryId(1), LocalUiaBookKind.Note, "x", -1L, null)))
        // 14 bytes of header, 15 full notes, and one note with the rest.
        val full = Array(15) { note(it + 1, "x".repeat(4096)) }
        val rest = 65536 - 14 - 15 * (35 + 4096) - 35
        assertEquals(65536, encodeLocalUiaBook(bookFrame(), 1L, 1, full.toList() + note(16, "x".repeat(rest))))
        assertFalse(encodes(*full, note(16, "x".repeat(rest + 1))))
    }

    @Test fun invalidIdsAndTextsAreNotEncoded() {
        for (id in listOf("", "0".repeat(32), "A".repeat(32), "g".repeat(32), "1".repeat(31), "1".repeat(33))) {
            assertFalse(id, encodes(LocalUiaBookEntry(id, LocalUiaBookKind.Note, "x", 0L, null)))
        }
        assertFalse(encodes(note(1), note(1, "y")))
        assertFalse("a lone surrogate must not change silently", encodes(note(1, "\uD800")))
        assertNull(encodeLocalUiaBook(bookFrame(), 0L, 1, emptyList()))
        assertNull(encodeLocalUiaBook(bookFrame(), 1L, 0, emptyList()))
    }

    @Test fun malformedBookFramesAreRejected() {
        fun decoded(change: (ByteBuffer, Int) -> Int): LocalUiaBookResult.Book? {
            val frame = bookFrame()
            val length = encodeLocalUiaBook(frame, 1L, 1, listOf(memory(1, "xy"), note(2, "z")))!!
            return decodeLocalUiaBook(frame, change(frame, length))
        }
        // Header 14, then id 16, kind 1, created 8, reminder 8, length 2, text.
        val second = 14 + 35 + 2
        assertNotNull(decoded { _, length -> length })
        for (length in listOf(-1, 0, 13, 14, second, LocalUiaBookFrameBytes + 1)) {
            assertNull("$length", decoded { _, _ -> length })
        }
        assertNull("short", decoded { _, length -> length - 1 })
        assertNull("trailing", decoded { _, length -> length + 1 })
        assertNull("revision", decoded { frame, length -> frame.putLong(0, 0L); length })
        assertNull("negative revision", decoded { frame, length -> frame.putLong(0, -1L); length })
        assertNull("segments", decoded { frame, length -> frame.putInt(8, 0); length })
        assertNull("count", decoded { frame, length -> frame.putShort(12, 129); length })
        assertNull("kind", decoded { frame, length -> frame.put(14 + 16, 3); length })
        assertNull("UTF-8", decoded { frame, length -> frame.put(14 + 35, 0xff.toByte()); length })
        assertNull("zero id", decoded { frame, length -> frame.put(14 + 15, 0); length })
        assertNull("duplicate id", decoded { frame, length -> frame.put(second + 15, 1); length })
        assertNull("negative creation time", decoded { frame, length -> frame.putLong(14 + 17, -1L); length })
        assertNull("memory with a reminder", decoded { frame, length -> frame.putLong(14 + 25, 1L); length })
        assertNull("negative reminder", decoded { frame, length -> frame.putLong(second + 25, -1L); length })
        assertNull("empty text", decoded { frame, length -> frame.putShort(second + 33, 0); length - 1 })
    }

    @Test fun bookTextsDoNotAppearInToString() {
        val entry = note(1, "Geheimnis")
        val book = LocalUiaBookResult.Book(1L, listOf(entry))
        for (shown in listOf(entry.toString(), book.toString(), book.entries.toString())) {
            assertFalse(shown, "Geheimnis" in shown || entry.id in shown)
        }
        assertEquals(entry, note(1, "Geheimnis"))
        assertEquals(entry.hashCode(), note(1, "Geheimnis").hashCode())
        assertNotEquals(entry, note(1, "anders"))
    }

    @Test fun aFailedAssignmentCreatesOneWorkSessionOnly() {
        for (failure in listOf(IllegalStateException(), UnsatisfiedLinkError())) {
            var created = 0
            val work = createWorkSessionOnce({ "session-${++created}" }) { throw failure }
            assertEquals("session-1", work.session)
            assertFalse(work.assigned)
            assertEquals(1, created)
        }
        val assigned = mutableListOf<String>()
        assertTrue(createWorkSessionOnce({ "one" }) { assigned.add(it) }.assigned)
        assertEquals(listOf("one"), assigned)
        assertThrows(IllegalArgumentException::class.java) {
            createWorkSessionOnce<String>({ throw IllegalArgumentException() }) { fail("nothing was created") }
        }
    }
}
