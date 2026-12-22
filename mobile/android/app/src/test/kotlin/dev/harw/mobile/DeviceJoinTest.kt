package dev.harw.mobile

import java.io.File
import javax.xml.parsers.DocumentBuilderFactory
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import org.w3c.dom.Element
import uniffi.harw_mobile_ffi.DeviceEnrollment
import uniffi.harw_mobile_ffi.MobileDeviceAccessDefault
import uniffi.harw_mobile_ffi.MobileDeviceAccessEnd
import uniffi.harw_mobile_ffi.MobileDeviceAccessException
import uniffi.harw_mobile_ffi.MobileDeviceAccessKind
import uniffi.harw_mobile_ffi.MobileDeviceAccessPage
import uniffi.harw_mobile_ffi.MobileDeviceAccessRequest
import uniffi.harw_mobile_ffi.MobileDeviceAccessState
import uniffi.harw_mobile_ffi.MobileDeviceAccessTerm
import uniffi.harw_mobile_ffi.MobileQrException
import uniffi.harw_mobile_ffi.MobileTier
import uniffi.harw_mobile_ffi.ScannedEnrollment

class DeviceJoinTest {
    private val open = "0123456789abcdef0123456789abcdef"
    private val other = "f".repeat(32)
    private val base = "https://admin.example"
    private val start = 1_000_000L

    private val scanned = ScannedEnrollment(
        enrollment = DeviceEnrollment(version = 1U, nodeId = "phone-new", publicKeyHex = "00", label = "New phone"),
        keyCode = "blake3:0011223344556677",
    )

    private fun days(count: Int) = MobileDeviceAccessTerm.Seconds((count * 86_400).toUInt())

    private fun request(
        id: String = "request",
        kind: MobileDeviceAccessKind = MobileDeviceAccessKind.JOIN,
        state: MobileDeviceAccessState = MobileDeviceAccessState.OPEN,
        node: String = scanned.enrollment.nodeId,
        keyCode: String = scanned.keyCode,
    ) = MobileDeviceAccessRequest(
        id = id, revision = 1UL, kind = kind, state = state, device = node, node = node, label = "New phone",
        keyCode = keyCode, currentRole = null, requestedRole = MobileTier.OBSERVER, assistant = null,
        currentEnd = null, proposed = days(30), needsMembership = false, createdUnix = 1L, closesUnix = 2L,
        decision = null,
    )

    private fun page(vararg requests: MobileDeviceAccessRequest, more: String? = null, owner: Boolean = true) =
        MobileDeviceAccessPage(
            revision = 1UL, owner = owner, defaults = emptyList(), ownRole = MobileTier.OWNER,
            ownRoleEnd = MobileDeviceAccessEnd.UntilRevoked, ownAssistants = emptyList(),
            requests = requests.toList(), more = more,
        )

    private fun liveRequest() = checkNotNull(openJoinRequest(open, base, start, start + AdminRequestMaxAgeMs))

    private fun problem(read: CodeRead<*>): Int = (read as CodeRead.Problem).text

    @Test fun everyRejectedCodeHasItsText() {
        assertNull(codeProblem(MobileQrException.InvalidFrame()))
        val damaged = listOf(
            MobileQrException.InvalidEncoding(), MobileQrException.Incomplete(),
            MobileQrException.InvalidLength(), MobileQrException.InvalidFields(),
        )
        for (error in damaged) assertEquals(R.string.device_join_code_damaged, codeProblem(error))
        val own = listOf(
            MobileQrException.EnrollmentCode(), MobileQrException.ServerProfileCode(), MobileQrException.UnknownCode(),
            MobileQrException.TooLong(), MobileQrException.IdentityMismatch(), MobileQrException.InvalidServer(),
        ).map { checkNotNull(codeProblem(it)) }
        assertEquals(own.size, own.toSet().size)
        assertFalse(R.string.device_join_code_damaged in own)
    }

    @Test fun anOversizedTextNeverReachesTheDecoder() {
        val read = readPastedCode("A".repeat(MaxCodeChars + 3)) { error("must not run") }
        assertEquals(R.string.device_join_code_too_long, problem(read))
        val allowed = "A".repeat(MaxCodeChars) + "\r\n"
        assertEquals(allowed, (readPastedCode(allowed) { it } as CodeRead.Value).value)
    }

    @Test fun damagedAndForeignCodesAreRejectedWithTheReason() {
        assertEquals(R.string.device_join_code_unknown, problem(readPastedCode(" \n") { it }))
        assertEquals(
            R.string.device_join_code_damaged,
            problem(readPastedCode<String>("HARW:ENROLL:1:?") { throw MobileQrException.InvalidEncoding() }),
        )
        assertEquals(
            R.string.device_join_code_server,
            problem(readPastedCode<String>("HARW:PROFILE:1:") { throw MobileQrException.ServerProfileCode() }),
        )
        assertEquals(
            R.string.device_join_code_damaged,
            problem(readPastedCode<String>("x") { throw IllegalStateException("fixture") }),
        )
    }

    @Test fun aServerCodeIsNotMistakenForAnotherCode() {
        assertEquals(R.string.device_join_code_device, problem(readPastedCode("HARW:ENROLL:1:AB\n", ::readServerCode)))
        assertEquals(R.string.device_join_code_unknown, problem(readPastedCode("https://example.org", ::readServerCode)))
        // A leading space is part of the text and never removed.
        assertEquals(R.string.device_join_code_unknown, problem(readPastedCode(" HARW:PROFILE:1:AB", ::readServerCode)))
    }

    @Test fun spacesReachTheDecoderUnchanged() {
        for (text in listOf(" AB", "AB ", " A B \n")) {
            assertEquals(text, (readPastedCode(text) { it } as CodeRead.Value).value)
        }
    }

    @Test fun pastingWorksWithoutTheCamera() {
        for (access in CameraAccess.entries) {
            val inputs = codeInputs(access)
            assertTrue("$access", CodeInput.Paste in inputs)
            assertEquals("$access", access == CameraAccess.Allowed, CodeInput.Camera in inputs)
        }
    }

    @Test fun theOwnerRoleCannotBeGiven() {
        assertEquals(listOf(MobileTier.OBSERVER, MobileTier.OPERATOR, MobileTier.MAINTAINER), AddDeviceRoles)
        assertThrows(IllegalArgumentException::class.java) {
            addDeviceApproval(MobileTier.OWNER, MobileDeviceAccessTerm.UntilRevoked)
        }
        for (role in AddDeviceRoles) {
            val approval = addDeviceApproval(role, days(7))
            assertEquals(role, approval.role)
            assertEquals(days(7), approval.term)
            assertFalse(approval.approvals)
            assertNull(approval.assistant)
        }
    }

    @Test fun theDurationStartsWithTheServersDefault() {
        val defaults = listOf(MobileDeviceAccessDefault(MobileTier.OPERATOR, days(12)))
        assertEquals(days(12), addDeviceDefault(defaults, MobileTier.OPERATOR))
        assertEquals(days(30), addDeviceDefault(defaults, MobileTier.OBSERVER))

        val usual = listOf(days(1), days(7), days(30), days(90), days(365), MobileDeviceAccessTerm.UntilRevoked)
        assertEquals(usual, addDeviceTerms(days(30)))
        assertEquals(usual, addDeviceTerms(MobileDeviceAccessTerm.UntilRevoked))
        assertEquals(usual.take(2) + days(12) + usual.drop(2), addDeviceTerms(days(12)))
    }

    @Test fun anOldServerAndAnUnknownOutcomeHaveTheirOwnTexts() {
        val rest = listOf(
            MobileDeviceAccessException.NotConnected(), MobileDeviceAccessException.SourceChanged(),
            MobileDeviceAccessException.Revoked(), MobileDeviceAccessException.Denied("fixture"),
            MobileDeviceAccessException.NotFound(), MobileDeviceAccessException.Changed(),
            MobileDeviceAccessException.Busy(), MobileDeviceAccessException.Invalid(),
            MobileDeviceAccessException.InvalidCode(), MobileDeviceAccessException.ReviewUsed(),
            MobileDeviceAccessException.Unavailable(),
        ).map(::addDeviceProblem)
        val unsupported = addDeviceProblem(MobileDeviceAccessException.Unsupported())
        val unknown = addDeviceProblem(MobileDeviceAccessException.OutcomeUnknown())
        assertNotEquals(unsupported, unknown)
        assertFalse(unsupported in rest)
        assertFalse(unknown in rest)
    }

    @Test fun onlyTheComparedDeviceMatchesARequest() {
        assertTrue(request().isFor(scanned))
        assertFalse(request(kind = MobileDeviceAccessKind.ROLE).isFor(scanned))
        assertFalse(request(node = "phone-other").isFor(scanned))
        assertFalse(request(keyCode = "blake3:7766554433221100").isFor(scanned))
    }

    @Test fun aLostAnswerIsClearedOnlyByACompleteList() = runBlocking {
        val asked = mutableListOf<String?>()
        val found = findProposal(scanned) { after ->
            asked += after
            if (after == null) page(request(node = "phone-other"), more = "next") else page(request(id = "mine"))
        }
        assertEquals("mine", (found as ProposalCheck.Found).request.id)
        assertEquals(listOf(null, "next"), asked)

        // An answer from an earlier attempt is not the request that was just sent.
        val refused = request(state = MobileDeviceAccessState.REFUSED)
        assertSame(ProposalCheck.Missing, findProposal(scanned) { page(refused) })
        assertSame(ProposalCheck.Unknown, findProposal(scanned) { page(owner = false) })
        var pages = 0
        assertSame(ProposalCheck.Unknown, findProposal(scanned) { pages++; page(more = "next") })
        assertEquals(50, pages)
    }

    @Test fun theDeviceNameHidesNothing() {
        assertEquals("Phone A", shownDeviceName("\u202ePhone\u0000 A\u200b "))
        assertEquals(64, shownDeviceName("a".repeat(100)).length)
        assertEquals("", shownDeviceName("\u200b\u202e"))
    }

    @Test fun nothingIsRepeatedEarlierThanAllowed() {
        var now = 10_000L
        val gate = JoinRepeatGate { now }
        // Directly after the original request, and with a clock that was set back.
        assertEquals(JoinRepeatMs, gate.remaining(0L))
        assertEquals(JoinRepeatMs, gate.remaining(-5_000L))
        assertEquals(5_000L, gate.remaining(60_000L))
        assertEquals(0L, gate.remaining(JoinRepeatMs))
        gate.mark()
        // Leaving the screen and coming back asks the same gate again.
        assertEquals(JoinRepeatMs, gate.remaining(500_000L))
        now += JoinRepeatMs - 1
        assertEquals(1L, gate.remaining(500_000L))
        now += 1
        assertEquals(0L, gate.remaining(500_000L))
    }

    @Test fun waitingAndSilenceContinueUntilTheApproval() = runBlocking {
        val approved = JoinAnswer.Approved(open, "data")
        val answers = ArrayDeque(listOf(JoinAnswer.Waiting, JoinAnswer.NoAnswer, approved))
        var now = start
        val pauses = mutableListOf<Long>()
        val shown = mutableListOf<JoinAnswer>()
        val last = repeatJoinRequest(
            liveRequest(), { now }, { JoinRepeatMs },
            pause = { pauses += it; now += it },
            send = { answers.removeFirst() },
            onAnswer = { shown += it },
        )
        assertSame(approved, last)
        assertEquals(List(3) { JoinRepeatMs }, pauses)
        assertEquals(listOf(JoinAnswer.Waiting, JoinAnswer.NoAnswer, approved), shown)
    }

    @Test fun aForeignAnswerEndsTheRepeating() = runBlocking {
        var sent = 0
        val last = repeatJoinRequest(
            liveRequest(), { start }, { 0L }, pause = {}, send = { sent++; JoinAnswer.Foreign }, onAnswer = {},
        )
        assertSame(JoinAnswer.Foreign, last)
        assertEquals(1, sent)
    }

    @Test fun nothingIsSentAtTheTimeLimit() = runBlocking {
        var now = start + 560_000L
        var sent = 0
        val last = repeatJoinRequest(
            liveRequest(), { now }, { JoinRepeatMs },
            pause = { now += it }, send = { sent++; JoinAnswer.Waiting }, onAnswer = {},
        )
        assertSame(JoinAnswer.Ended, last)
        assertEquals(0, sent)
    }

    @Test fun leavingTheScreenDuringThePauseSendsNothing() = runBlocking {
        var sent = 0
        val job = launch(start = CoroutineStart.UNDISPATCHED) {
            repeatJoinRequest(
                liveRequest(), { start }, { JoinRepeatMs },
                pause = { awaitCancellation() }, send = { sent++; JoinAnswer.Waiting }, onAnswer = {},
            )
        }
        job.cancelAndJoin()
        assertTrue(job.isCancelled)
        assertEquals(0, sent)
    }

    @Test fun onlyALiveRequestOfThisPhoneIsRepeated() {
        val deadline = start + AdminRequestMaxAgeMs
        assertNull(openJoinRequest(null, base, start, deadline))
        assertNull(openJoinRequest("0123", base, start, deadline))
        assertNull(openJoinRequest(open.uppercase(), base, start, deadline))
        for (address in listOf(null, "http://admin.example", "$base/", "https://user@admin.example")) {
            assertNull("$address", openJoinRequest(open, address, start, deadline))
        }

        val request = liveRequest()
        assertFalse(request.allows(start - 1))
        assertTrue(request.allows(start))
        assertTrue(request.allows(start + 569_999L))
        assertFalse(request.allows(start + 570_000L))

        // The server reported less remaining time: 200 seconds plus the grace time.
        val shortened = checkNotNull(openJoinRequest(open, base, start, start + 500_000L))
        assertTrue(shortened.allows(start + 169_999L))
        assertFalse(shortened.allows(start + 170_000L))
    }

    @Test fun onlyTheLinkOfTheOpenRequestIsAccepted() {
        val link = "harw://profile?req=$open&data=eyJ2IjoxfQ"
        val approved = joinAnswer(open, open, true, link) as JoinAnswer.Approved
        assertEquals(open, approved.req)
        assertEquals("eyJ2IjoxfQ", approved.data)

        assertSame(JoinAnswer.Waiting, joinAnswer(open, open, false, null))
        assertSame(JoinAnswer.Waiting, joinAnswer(open, open, false, link))
        assertSame(JoinAnswer.Foreign, joinAnswer(open, other, true, link))
        assertSame(JoinAnswer.Foreign, joinAnswer(open, null, false, null))
        for (bad in listOf(
            null,
            "harw://profile?req=$other&data=eyJ2IjoxfQ",
            "harw://open?req=$open&data=eyJ2IjoxfQ",
            "harw://profile?req=$open&data=",
            "harw://profile?req=$open&data=ab=cd",
            "$link&data=other",
            "$link\n",
            "harw://profile?req=$open&data=${"A".repeat(20_001)}",
        )) assertSame("$bad".take(80), JoinAnswer.Foreign, joinAnswer(open, open, true, bad))
    }

    private fun texts(file: File): List<Pair<String, String>> {
        val nodes = DocumentBuilderFactory.newInstance().newDocumentBuilder().parse(file).documentElement.childNodes
        return (0 until nodes.length).mapNotNull { nodes.item(it) as? Element }
            .map { it.getAttribute("name") to it.textContent }
    }

    @Test fun everyLanguageHasTheSameDeviceTexts() {
        val name = "device_join_strings.xml"
        val placeholder = Regex("""%[0-9]+[$][a-z]""")
        fun placeholders(text: String) = placeholder.findAll(text).map { it.value }.sorted().toList()
        val english = texts(File("src/main/res/values/$name"))
        val expected = english.toMap().mapValues { placeholders(it.value) }
        assertTrue("No texts found", english.isNotEmpty())
        for (folder in listOf("values", "values-de", "values-es", "values-fr")) {
            val entries = texts(File("src/main/res/$folder/$name"))
            assertEquals("$folder duplicates", entries.size, entries.toMap().size)
            assertEquals(folder, expected.keys, entries.toMap().keys)
            for ((key, text) in entries) {
                assertTrue("$folder $key prefix", key.startsWith("device_join_"))
                assertTrue("$folder $key is blank", text.isNotBlank())
                assertEquals("$folder $key", expected[key], placeholders(text))
                assertTrue("$folder $key has a stray percent sign", '%' !in placeholder.replace(text, ""))
                assertTrue("$folder $key has a raw apostrophe", '\'' !in text)
            }
            val elsewhere = File("src/main/res/$folder").listFiles().orEmpty()
                .filter { it.extension == "xml" && it.name != name }.flatMap(::texts).map { it.first }.toSet()
            assertEquals("$folder names used twice", emptySet<String>(), expected.keys intersect elsewhere)
        }
    }
}
