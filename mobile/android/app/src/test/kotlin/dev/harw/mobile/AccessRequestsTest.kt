package dev.harw.mobile

import java.io.File
import javax.xml.parsers.DocumentBuilderFactory
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.yield
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import org.w3c.dom.Element
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.MobileDeviceAccessApproval
import uniffi.harw_mobile_ffi.MobileDeviceAccessAsk
import uniffi.harw_mobile_ffi.MobileDeviceAccessAssistant
import uniffi.harw_mobile_ffi.MobileDeviceAccessChoice
import uniffi.harw_mobile_ffi.MobileDeviceAccessDecidedBy
import uniffi.harw_mobile_ffi.MobileDeviceAccessDecision
import uniffi.harw_mobile_ffi.MobileDeviceAccessDetail
import uniffi.harw_mobile_ffi.MobileDeviceAccessEnd
import uniffi.harw_mobile_ffi.MobileDeviceAccessException
import uniffi.harw_mobile_ffi.MobileDeviceAccessKind
import uniffi.harw_mobile_ffi.MobileDeviceAccessOwn
import uniffi.harw_mobile_ffi.MobileDeviceAccessPage
import uniffi.harw_mobile_ffi.MobileDeviceAccessRequest
import uniffi.harw_mobile_ffi.MobileDeviceAccessReview
import uniffi.harw_mobile_ffi.MobileDeviceAccessRight
import uniffi.harw_mobile_ffi.MobileDeviceAccessState
import uniffi.harw_mobile_ffi.MobileDeviceAccessTerm
import uniffi.harw_mobile_ffi.MobileTier
import uniffi.harw_mobile_ffi.ServerProfile

class AccessRequestsTest {
    private val chat = listOf(
        MobileDeviceAccessRight.DISCOVER, MobileDeviceAccessRight.READ_CONVERSATION, MobileDeviceAccessRight.SEND_MESSAGE,
    )
    private val assistant = MobileDeviceAccessAssistant("instance-exact-1", "Fixture assistant", chat)
    private val profile = ServerProfile(
        version = 1U, label = "Fixture", endpoint = "127.0.0.1:7410", serverNodeId = "server-node",
        serverPublicKeyHex = "00",
    )
    private val source: AccessSource = SessionProfileVisit("fixture", 1L) to profile
    private val scopeKey = "scope-fixture"

    private fun days(count: Int) = MobileDeviceAccessTerm.Seconds((count * 86_400).toUInt())

    private fun request(
        id: String = "request",
        revision: ULong = 1UL,
        kind: MobileDeviceAccessKind = MobileDeviceAccessKind.RENEWAL,
        state: MobileDeviceAccessState = MobileDeviceAccessState.OPEN,
        node: String = "phone-other",
        currentRole: MobileTier? = MobileTier.OPERATOR,
        requestedRole: MobileTier? = null,
        assistant: MobileDeviceAccessAssistant? = this.assistant,
        currentEnd: MobileDeviceAccessEnd? = MobileDeviceAccessEnd.At(500L),
        createdUnix: Long = 100L,
        decision: MobileDeviceAccessDecision? = null,
    ) = MobileDeviceAccessRequest(
        id = id, revision = revision, kind = kind, state = state, device = node, node = node, label = "Private name",
        keyCode = "blake3:0011223344556677", currentRole = currentRole, requestedRole = requestedRole,
        assistant = assistant, currentEnd = currentEnd, proposed = days(30), needsMembership = false,
        createdUnix = createdUnix, closesUnix = 900L, decision = decision,
    )

    private fun page(
        vararg requests: MobileDeviceAccessRequest,
        owner: Boolean = true,
        more: String? = null,
        role: MobileTier = if (owner) MobileTier.OWNER else MobileTier.OBSERVER,
        roleEnd: MobileDeviceAccessEnd = MobileDeviceAccessEnd.UntilRevoked,
        own: List<MobileDeviceAccessOwn> = emptyList(),
    ) = MobileDeviceAccessPage(
        revision = 4UL, owner = owner, defaults = emptyList(), ownRole = role, ownRoleEnd = roleEnd,
        ownAssistants = own, requests = requests.toList(), more = more,
    )

    private fun approve(approval: MobileDeviceAccessApproval) = MobileDeviceAccessChoice.Approve(approval)

    private fun applied(approval: MobileDeviceAccessApproval, at: Long, end: MobileDeviceAccessEnd?) =
        MobileDeviceAccessDecision(
            choice = approve(approval), by = MobileDeviceAccessDecidedBy.Local, atUnix = at, end = end, failure = null,
        )

    // Review and choices

    @Test fun theReviewShowsEveryFieldExactly() {
        val shown = request()
        val before = MobileDeviceAccessApproval(
            term = days(1), role = null, approvals = true,
            assistant = assistant.copy(permissions = chat + MobileDeviceAccessRight.OBSERVE_ACTIVITY),
        )
        val after = MobileDeviceAccessApproval(
            term = days(30), role = null, approvals = true,
            assistant = assistant.copy(permissions = chat.take(2)),
        )
        val rows = accessReviewRows(MobileDeviceAccessReview(shown, before, approve(after)))
        fun row(field: AccessReviewField) = rows.single { it.field == field }

        val term = row(AccessReviewField.Term)
        assertEquals(AccessValue.Until(MobileDeviceAccessEnd.At(500L)), term.before)
        assertEquals(AccessValue.Lasts(days(30)), term.after)
        assertEquals(true, term.changed)
        val role = row(AccessReviewField.Role)
        assertEquals(AccessValue.Tier(MobileTier.OPERATOR), role.before)
        assertEquals(role.before, role.after)
        assertEquals(false, role.changed)
        val approvals = row(AccessReviewField.Approvals)
        assertEquals(AccessValue.Flag(true), approvals.after)
        assertEquals(false, approvals.changed)
        assertEquals(AccessValue.Assistant("Fixture assistant", "instance-exact-1"), row(AccessReviewField.Assistant).after)

        val rights = rows.filter { it.field == AccessReviewField.Right }.associateBy { it.right }
        assertEquals((chat + MobileDeviceAccessRight.OBSERVE_ACTIVITY).toSet(), rights.keys)
        assertEquals(false, rights.getValue(MobileDeviceAccessRight.DISCOVER).changed)
        for (removed in listOf(MobileDeviceAccessRight.SEND_MESSAGE, MobileDeviceAccessRight.OBSERVE_ACTIVITY)) {
            assertEquals(AccessValue.Flag(true), rights.getValue(removed).before)
            assertEquals(AccessValue.Flag(false), rights.getValue(removed).after)
            assertEquals(true, rights.getValue(removed).changed)
        }
    }

    @Test fun aMissingPresentAccessIsNotShownAsNoAccess() {
        val after = MobileDeviceAccessApproval(days(30), null, false, assistant)
        val known = accessReviewRows(MobileDeviceAccessReview(request(currentEnd = null), null, approve(after)))
        for (row in known) if (row.field != AccessReviewField.Role) {
            assertEquals("${row.field}", AccessValue.Unknown, row.before)
            assertNull("${row.field}", row.changed)
        }
        assertEquals(AccessValue.Tier(MobileTier.OPERATOR), known.single { it.field == AccessReviewField.Role }.before)

        val join = request(
            kind = MobileDeviceAccessKind.JOIN, currentRole = null, requestedRole = MobileTier.OBSERVER,
            assistant = null, currentEnd = null,
        )
        val given = MobileDeviceAccessApproval(days(30), MobileTier.OBSERVER, false, null)
        for (row in accessReviewRows(MobileDeviceAccessReview(join, null, approve(given)))) {
            assertEquals("${row.field}", AccessValue.New, row.before)
        }
        assertTrue(accessReviewRows(MobileDeviceAccessReview(join, null, MobileDeviceAccessChoice.Refuse)).isEmpty())
    }

    @Test fun theOwnerRoleCannotBeBuilt() {
        val role = request(
            kind = MobileDeviceAccessKind.ROLE, requestedRole = MobileTier.MAINTAINER, assistant = null,
        )
        val choice = accessSelection(role)
        assertEquals(MobileTier.MAINTAINER, checkNotNull(accessApproval(role, choice)).role)
        assertNull(accessApproval(role, choice.copy(role = MobileTier.OWNER)))
        assertNull(accessApproval(role, choice.copy(role = null)))
        assertNull(accessSelection(role.copy(requestedRole = MobileTier.OWNER)).role)
        // A renewal never carries a role, whatever was chosen.
        assertNull(checkNotNull(accessApproval(request(), accessSelection(request()).copy(role = MobileTier.MAINTAINER))).role)
    }

    @Test fun anOwnerDeviceIsRenewedOnlyUntilRevoked() {
        for (kind in listOf(MobileDeviceAccessKind.RENEWAL, MobileDeviceAccessKind.ACCESS)) {
            val shown = request(kind = kind, currentRole = MobileTier.OWNER)
            val choice = accessSelection(shown)
            assertEquals(MobileDeviceAccessTerm.UntilRevoked, choice.term)
            assertNotNull(accessApproval(shown, choice))
            assertNull(accessApproval(shown, choice.copy(term = days(30))))
        }
    }

    @Test fun onlyShownRightsCanBeGiven() {
        val shown = request()
        val wide = accessSelection(shown).copy(rights = MobileDeviceAccessRight.entries.toSet())
        val given = checkNotNull(checkNotNull(accessApproval(shown, wide)).assistant)
        assertEquals(chat, given.permissions)
        assertEquals("instance-exact-1", given.instance)
        assertNull(accessApproval(shown, wide.copy(rights = emptySet())))
        // Only a role request can leave out the assistant.
        assertNull(accessApproval(shown, wide.copy(assistant = false)))
        val combined = request(kind = MobileDeviceAccessKind.ROLE, requestedRole = MobileTier.OPERATOR)
        assertNull(checkNotNull(accessApproval(combined, accessSelection(combined).copy(assistant = false))).assistant)
    }

    @Test fun rightsKeepWhatTheyNeed() {
        val all = MobileDeviceAccessRight.entries
        val read = MobileDeviceAccessRight.READ_CONVERSATION
        val send = MobileDeviceAccessRight.SEND_MESSAGE
        val observe = MobileDeviceAccessRight.OBSERVE_ACTIVITY
        val discover = MobileDeviceAccessRight.DISCOVER
        assertEquals(setOf(discover), toggleAccessRight(setOf(discover), discover, all))
        assertEquals(setOf(discover, read, send), toggleAccessRight(setOf(discover), send, all))
        for (right in listOf(MobileDeviceAccessRight.CONFIGURE, MobileDeviceAccessRight.MANAGE_DEVICES)) {
            assertEquals(setOf(discover, read, send, right), toggleAccessRight(setOf(discover), right, all))
        }
        for (right in listOf(
            MobileDeviceAccessRight.DELEGATE_TASKS, MobileDeviceAccessRight.STEER_TASKS, MobileDeviceAccessRight.CANCEL_TASKS,
        )) {
            val chosen = toggleAccessRight(setOf(discover), right, all)
            assertEquals(setOf(discover, read, send, observe, right), chosen)
            assertEquals(setOf(discover, read, send), toggleAccessRight(chosen, observe, all))
            assertEquals(setOf(discover, observe), toggleAccessRight(chosen, read, all))
        }
        // Neither the right nor what it needs is added when the request does not name it.
        assertEquals(setOf(discover), toggleAccessRight(setOf(discover), observe, chat))
        assertEquals(setOf(discover), toggleAccessRight(setOf(discover), send, listOf(discover, send)))
    }

    @Test fun nobodyDecidesAboutTheOwnDevice() {
        assertTrue(accessDecidable(request(), owner = true, ownNode = "phone-own"))
        assertFalse(accessDecidable(request(), owner = false, ownNode = "phone-own"))
        assertFalse(accessDecidable(request(), owner = true, ownNode = "phone-other"))
        assertFalse(accessDecidable(request(), owner = true, ownNode = null))
        assertFalse(accessDecidable(request(state = MobileDeviceAccessState.APPLYING), owner = true, ownNode = "phone-own"))
    }

    // The model

    private inner class Fake(private val rows: MutableMap<String, MobileDeviceAccessRequest>) : AccessRequestCalls {
        constructor(row: MobileDeviceAccessRequest) : this(mutableMapOf(row.id to row))

        var gets = 0
        var decides = 0
        var closes = 0
        var asks = 0
        val reviews = mutableListOf<MobileDeviceAccessChoice>()
        var readPage: (String?) -> MobileDeviceAccessPage = { page(*rows.values.toTypedArray()) }
        var getError: Exception? = null
        var askError: Exception? = null
        var reviewError: (MobileDeviceAccessChoice) -> Exception? = { null }
        var reviewGate: CompletableDeferred<Unit>? = null
        var decide: suspend () -> MobileDeviceAccessRequest = { error("no decision expected") }
        var serverProfile: ServerProfile? = null

        fun put(row: MobileDeviceAccessRequest) {
            rows[row.id] = row
        }

        override suspend fun page(profile: ServerProfile, after: String?) = readPage(after)

        override suspend fun get(profile: ServerProfile, id: String): MobileDeviceAccessDetail {
            gets++
            getError?.let { throw it }
            return MobileDeviceAccessDetail(rows.getValue(id), serverProfile)
        }

        override suspend fun ask(profile: ServerProfile, ask: MobileDeviceAccessAsk): MobileDeviceAccessRequest {
            asks++
            askError?.let { throw it }
            return rows.values.first()
        }

        override suspend fun review(
            profile: ServerProfile, id: String, revision: ULong, choice: MobileDeviceAccessChoice,
        ): AccessReviewed {
            reviews += choice
            reviewGate?.await()
            reviewError(choice)?.let { throw it }
            return AccessReviewed(
                MobileDeviceAccessReview(rows.getValue(id), null, choice),
                send = {
                    decides++
                    decide()
                },
                release = { closes++ },
            )
        }

        override suspend fun setDefault(
            profile: ServerProfile, role: MobileTier, term: MobileDeviceAccessTerm, revision: ULong,
        ): MobileDeviceAccessPage = throw MobileDeviceAccessException.OutcomeUnknown()

        override suspend fun serverCode(profile: ServerProfile) = "HARW:PROFILE:fixture"
    }

    private suspend fun settle() = repeat(30) { yield() }

    private fun CoroutineScope.modelOf(calls: Fake, visit: () -> AccessSource? = { source }) =
        AccessRequestsModel(this, calls, visit, pause = { yield() })

    private fun AccessRequestsModel.step() = checkNotNull(detail.value).step

    private suspend fun AccessRequestsModel.reviewed(row: MobileDeviceAccessRequest): AccessStep.Reviewed {
        open(row.id)
        settle()
        review(accessSelection(row))
        settle()
        return step() as AccessStep.Reviewed
    }

    @Test fun aCancelledConfirmationSendsNothing() = runBlocking {
        val calls = Fake(request())
        val model = modelOf(calls)
        val first = model.reviewed(request())
        model.decide(first, { true }) { _, result -> result("cancelled") }
        settle()
        val again = model.step() as AccessStep.Reviewed
        assertEquals("cancelled", model.detail.value?.note?.literal)
        model.decide(again, { true }) { onAbandoned, _ -> onAbandoned() }
        settle()
        // Confirmed, but the window is no longer in front or unlocked.
        model.decide(model.step() as AccessStep.Reviewed, { false }) { _, result -> result(null) }
        settle()
        assertTrue(model.step() is AccessStep.Reviewed)
        assertEquals(0, calls.decides)
        model.close()
        assertEquals(1, calls.closes)
    }

    @Test fun oneConfirmationSendsExactlyOnce() = runBlocking {
        val calls = Fake(request())
        val model = modelOf(calls)
        val reviewed = model.reviewed(request())
        assertEquals(0, calls.decides)
        calls.decide = {
            request(revision = 2UL, state = MobileDeviceAccessState.APPLIED).also(calls::put)
        }
        var answer: (String?) -> Unit = {}
        model.decide(reviewed, { true }) { _, result -> answer = result }
        // A second tap while the prompt is open, then a prompt that answers twice.
        model.decide(reviewed, { true }) { _, result -> result(null) }
        answer(null)
        answer(null)
        settle()
        answer(null)
        model.decide(reviewed, { true }) { _, result -> result(null) }
        settle()
        assertEquals(1, calls.decides)
        assertEquals(1, calls.closes)
        assertSame(AccessStep.Shown, model.step())
        assertEquals(MobileDeviceAccessState.APPLIED, model.detail.value?.request?.state)
    }

    @Test fun aReviewCanBeSentOnlyOnce() {
        runBlocking {
            var sent = 0
            val reviewed = AccessReviewed(
                MobileDeviceAccessReview(request(), null, MobileDeviceAccessChoice.Refuse),
                send = {
                    sent++
                    request()
                },
                release = {},
            )
            reviewed.decide()
            assertThrows(MobileDeviceAccessException.ReviewUsed::class.java) { runBlocking { reviewed.decide() } }
            assertEquals(1, sent)
        }
    }

    @Test fun aLostAnswerIsOnlyReadAgain() = runBlocking {
        val calls = Fake(request())
        val model = modelOf(calls)
        val reviewed = model.reviewed(request())
        calls.decide = { throw MobileDeviceAccessException.OutcomeUnknown() }
        calls.getError = MobileDeviceAccessException.NotConnected()
        val gets = calls.gets
        val reviews = calls.reviews.size
        model.decide(reviewed, { true }) { _, result -> result(null) }
        settle()
        assertSame(AccessStep.Unknown, model.step())
        assertEquals(gets + 1, calls.gets)
        // Neither a new review nor a second decision before the state is known.
        model.review(null)
        model.decide(reviewed, { true }) { _, result -> result(null) }
        settle()
        assertEquals(reviews, calls.reviews.size)
        model.check()
        settle()
        assertSame(AccessStep.Unknown, model.step())

        calls.getError = null
        model.check()
        settle()
        assertSame(AccessStep.Shown, model.step())
        assertEquals(listOf(R.string.device_access_not_recorded), model.detail.value?.note?.texts)
        assertEquals(1, calls.decides)
        assertEquals(reviews, calls.reviews.size)
    }

    @Test fun everyUnclearFailureAfterSendingCountsAsUnknown() = runBlocking {
        for (error in listOf(
            MobileDeviceAccessException.Unavailable(), MobileDeviceAccessException.Revoked(), IllegalStateException("fixture"),
        )) {
            val calls = Fake(request())
            val model = modelOf(calls)
            val reviewed = model.reviewed(request())
            calls.decide = { throw error }
            calls.getError = error
            model.decide(reviewed, { true }) { _, result -> result(null) }
            settle()
            assertSame("$error", AccessStep.Unknown, model.step())
            assertEquals(1, calls.decides)
        }
    }

    @Test fun aClearRefusalNeedsANewReview() = runBlocking {
        val calls = Fake(request())
        val model = modelOf(calls)
        val reviewed = model.reviewed(request())
        calls.decide = { throw MobileDeviceAccessException.Denied("server detail") }
        model.decide(reviewed, { true }) { _, result -> result(null) }
        settle()
        assertSame(AccessStep.Shown, model.step())
        val note = checkNotNull(model.detail.value?.note)
        assertEquals(listOf(R.string.device_access_error_denied, R.string.device_access_nothing_sent), note.texts)
        assertNull(note.literal)
        assertEquals(1, calls.closes)
    }

    @Test fun staleAndAlreadyDecidedAreToldApart() = runBlocking {
        for ((state, text) in listOf(
            MobileDeviceAccessState.OPEN to R.string.device_access_error_changed,
            MobileDeviceAccessState.REFUSED to R.string.device_access_error_decided,
        )) {
            val calls = Fake(request())
            val model = modelOf(calls)
            val reviewed = model.reviewed(request())
            calls.decide = { throw MobileDeviceAccessException.Changed() }
            calls.put(request(revision = 2UL, state = state))
            model.decide(reviewed, { true }) { _, result -> result(null) }
            settle()
            assertSame(AccessStep.Shown, model.step())
            assertEquals(state, model.detail.value?.request?.state)
            assertEquals(listOf(text), model.detail.value?.note?.texts)
        }
    }

    @Test fun anotherServerStopsReviewAndConfirmation() = runBlocking {
        val other: AccessSource = SessionProfileVisit("other", 1L) to profile
        var current: AccessSource? = source
        val calls = Fake(request())
        val waiting = modelOf(calls) { current }
        waiting.open("request")
        settle()
        calls.reviewGate = CompletableDeferred()
        waiting.review(accessSelection(request()))
        settle()
        current = other
        calls.reviewGate?.complete(Unit)
        settle()
        assertNull(waiting.detail.value)
        assertEquals(1, calls.closes)
        assertEquals(listOf(R.string.device_access_error_source), waiting.note.value?.texts)

        current = source
        calls.reviewGate = null
        val confirming = modelOf(calls) { current }
        val reviewed = confirming.reviewed(request())
        var answer: (String?) -> Unit = {}
        confirming.decide(reviewed, { true }) { _, result -> answer = result }
        current = other
        answer(null)
        settle()
        assertNull(confirming.detail.value)
        assertEquals(0, calls.decides)
        assertEquals(2, calls.closes)
    }

    @Test fun approvalsAreTriedAgainOnlyAfterADenial() = runBlocking {
        fun flags(calls: Fake) = calls.reviews.map { (it as MobileDeviceAccessChoice.Approve).approval.approvals }
        val denied = Fake(request())
        denied.reviewError = {
            if ((it as MobileDeviceAccessChoice.Approve).approval.approvals) null else MobileDeviceAccessException.Denied("x")
        }
        val shown = modelOf(denied).reviewed(request()).review.shown
        assertEquals(listOf(false, true), flags(denied))
        assertTrue((shown.after as MobileDeviceAccessChoice.Approve).approval.approvals)

        val busy = Fake(request())
        busy.reviewError = { MobileDeviceAccessException.Busy() }
        val model = modelOf(busy)
        model.open("request")
        settle()
        model.review(accessSelection(request()))
        settle()
        assertEquals(listOf(false), flags(busy))
        assertSame(AccessStep.Shown, model.step())

        val join = request(
            kind = MobileDeviceAccessKind.JOIN, currentRole = null, requestedRole = MobileTier.OBSERVER,
            assistant = null, currentEnd = null,
        )
        val fresh = Fake(join)
        fresh.reviewError = { MobileDeviceAccessException.Denied("x") }
        val approval = addDeviceApproval(MobileTier.OPERATOR, days(7))
        val added = modelOf(fresh)
        added.proposed(join.id, approval)
        settle()
        assertEquals(listOf<MobileDeviceAccessChoice>(approve(approval)), fresh.reviews)
        assertEquals(listOf(R.string.device_access_error_denied), added.detail.value?.note?.texts)
    }

    @Test fun aTappedNoticeIsNotHiddenBehindAnOpenScan() = runBlocking {
        val model = modelOf(Fake(request()))
        model.showAdding(true)
        assertTrue(model.adding.value)
        model.open("request")
        assertFalse(model.adding.value)
        settle()
        assertEquals("request", model.detail.value?.request?.id)
        assertSame(AccessStep.Shown, model.step())
    }

    @Test fun theServerCodeComesOnlyFromReadingAnApprovedDevice() = runBlocking {
        val row = request(
            kind = MobileDeviceAccessKind.JOIN, state = MobileDeviceAccessState.APPLIED, assistant = null,
            requestedRole = MobileTier.OBSERVER,
        )
        val calls = Fake(row)
        val model = modelOf(calls)
        model.open(row.id)
        settle()
        assertSame(AccessServerCode.Unavailable, model.detail.value?.code)
        calls.serverProfile = profile
        model.check()
        settle()
        assertEquals("HARW:PROFILE:fixture", (model.detail.value?.code as AccessServerCode.Ready).text)
    }

    @Test fun anErrorIsNeverAnEmptyList() = runBlocking {
        val calls = Fake(request())
        val model = modelOf(calls)
        calls.readPage = { throw MobileDeviceAccessException.Unsupported() }
        model.reload()
        settle()
        assertEquals(AccessList.Failed(R.string.device_access_error_unsupported), model.list.value)

        calls.readPage = { after ->
            if (after == null) page(request(id = "one"), more = "one") else throw MobileDeviceAccessException.Busy()
        }
        model.reload()
        settle()
        val part = model.list.value as AccessList.Ready
        assertFalse(part.complete)
        assertEquals(listOf("one"), part.page.requests.map { it.id })

        // A list that changed between two pages is read from the start.
        var starts = 0
        calls.readPage = { after ->
            when {
                after == null -> page(request(id = "one"), more = "one").also { starts++ }
                starts == 1 -> throw MobileDeviceAccessException.Changed()
                else -> page(request(id = "two"))
            }
        }
        model.reload()
        settle()
        val whole = model.list.value as AccessList.Ready
        assertTrue(whole.complete)
        assertEquals(2, starts)
        assertEquals(listOf("one", "two"), whole.page.requests.map { it.id })

        var reads = 0
        calls.readPage = { page(request(id = "row-${reads++}"), more = "next") }
        model.reload()
        settle()
        assertEquals(5, reads)
        assertFalse((model.list.value as AccessList.Ready).complete)

        val offline = modelOf(calls) { null }
        offline.reload()
        assertEquals(AccessList.Failed(R.string.device_access_offline), offline.list.value)
    }

    @Test fun aQuestionWithoutAnswerWaitsForTheList() = runBlocking {
        val calls = Fake(request())
        val model = modelOf(calls)
        calls.askError = MobileDeviceAccessException.OutcomeUnknown()
        calls.readPage = { throw MobileDeviceAccessException.NotConnected() }
        val ask = MobileDeviceAccessAsk.Role(MobileTier.OPERATOR)
        model.ask(ask)
        settle()
        assertEquals(AccessAsking.Check, model.asking.value)
        model.ask(ask)
        settle()
        assertEquals(1, calls.asks)
        calls.readPage = { page(owner = false) }
        model.reload()
        settle()
        assertEquals(AccessAsking.Ready, model.asking.value)
    }

    @Test fun everyProblemHasItsText() {
        val rest = listOf(
            MobileDeviceAccessException.NotConnected(), MobileDeviceAccessException.SourceChanged(),
            MobileDeviceAccessException.Revoked(), MobileDeviceAccessException.Denied("fixture"),
            MobileDeviceAccessException.NotFound(), MobileDeviceAccessException.Changed(),
            MobileDeviceAccessException.Busy(), MobileDeviceAccessException.Invalid(),
            MobileDeviceAccessException.Unavailable(), MobileDeviceAccessException.OutcomeUnknown(),
        ).map(::accessProblem)
        assertEquals(rest.size, rest.toSet().size)
        val unsupported = accessProblem(MobileDeviceAccessException.Unsupported())
        assertFalse(unsupported in rest)
        assertNotEquals(R.string.device_access_empty, unsupported)
        assertFalse(R.string.device_access_empty in rest)
    }

    // What the lists show

    @Test fun anotherPhoneCanOnlyAsk() {
        val fresh = accessAskOptions(page(owner = false))
        assertEquals(
            MobileDeviceAccessAsk.Assistant(null, chat), fresh.single { it.kind == AccessAskKind.Chat }.ask,
        )
        assertEquals(chat, fresh.single { it.kind == AccessAskKind.Chat }.rights)
        assertEquals(
            listOf(MobileTier.OPERATOR, MobileTier.MAINTAINER),
            fresh.filter { it.kind == AccessAskKind.Role }.map { it.role },
        )
        assertTrue(fresh.none { it.kind == AccessAskKind.LongerRole })

        val limited = accessAskOptions(
            page(
                owner = false, roleEnd = MobileDeviceAccessEnd.At(900L),
                own = listOf(
                    MobileDeviceAccessOwn(assistant, MobileDeviceAccessEnd.At(900L)),
                    MobileDeviceAccessOwn(assistant.copy(instance = "permanent"), MobileDeviceAccessEnd.UntilRevoked),
                ),
            ),
        )
        assertTrue(limited.none { it.kind == AccessAskKind.Chat })
        assertEquals(
            MobileDeviceAccessAsk.Assistant("instance-exact-1", chat),
            limited.single { it.kind == AccessAskKind.Extend }.ask,
        )
        assertEquals(
            MobileDeviceAccessAsk.Role(MobileTier.OBSERVER), limited.single { it.kind == AccessAskKind.LongerRole }.ask,
        )
        assertTrue(accessAskOptions(page(role = MobileTier.OWNER)).none { it.role != null })
    }

    @Test fun devicesComeFromTheNewestKnownAccess() {
        val given = MobileDeviceAccessApproval(days(30), MobileTier.MAINTAINER, false, null)
        val rows = listOf(
            request(id = "old", createdUnix = 100L),
            request(
                id = "role", kind = MobileDeviceAccessKind.ROLE, state = MobileDeviceAccessState.APPLIED, assistant = null,
                createdUnix = 150L, decision = applied(given, 200L, MobileDeviceAccessEnd.At(9_000L)),
            ),
            request(
                id = "join", node = "phone-unknown", kind = MobileDeviceAccessKind.JOIN, currentRole = null,
                assistant = null, currentEnd = null,
            ),
        )
        val device = accessDevices(rows).single()
        assertEquals("phone-other", device.node)
        assertEquals(MobileTier.MAINTAINER, device.role)
        assertEquals(MobileDeviceAccessEnd.At(9_000L), device.roleEnd)
        assertEquals(
            listOf(AccessDeviceAssistant("instance-exact-1", "Fixture assistant", MobileDeviceAccessEnd.At(500L))),
            device.assistants,
        )
        // The end of an assistant access says nothing about the end of the role.
        assertNull(accessDevices(rows.take(1)).single().roleEnd)
        // A decision that was not carried out gives nothing.
        val failed = rows[1].copy(state = MobileDeviceAccessState.FAILED)
        assertEquals(MobileTier.OPERATOR, accessDevices(listOf(failed)).single().role)
    }

    // Notices and memory

    private fun plan(
        page: MobileDeviceAccessPage, alerted: Set<String> = emptySet(), shown: Set<String> = emptySet(),
    ) = accessAlertPlan(scopeKey, page, "phone-own", alerted, shown)

    @Test fun eachRevisionIsAnnouncedOnce() {
        val first = plan(page(request(), request(id = "own", node = "phone-own")))
        val visit = AccessRequestVisit(scopeKey, "request", 1UL)
        assertEquals(listOf(visit), first.post)
        val alerted = setOf(accessAlertHash(visit))
        assertTrue(plan(page(request()), alerted).post.isEmpty())
        assertEquals(alerted, plan(page(request()), alerted).alerted)

        // The same after a restart, from what was saved.
        val saved = AccessMemory("phone-own", owner = true, roleEnd = null, alerted = alerted)
        val restored = checkNotNull(decodeAccessMemory(encodeAccessMemory(saved)))
        assertEquals(saved, restored)
        assertTrue(plan(page(request()), restored.alerted).post.isEmpty())

        val next = plan(page(request(revision = 2UL)), alerted)
        assertEquals(listOf(visit.copy(revision = 2UL)), next.post)
        assertTrue(next.alerted.isEmpty())
        // One place per request, so the new notice replaces the old one.
        assertTrue(next.withdraw.isEmpty())
    }

    @Test fun onlyACompleteAnswerWithdrawsANotice() {
        val tag = accessNoticeTag(scopeKey, "gone")
        val alerted = setOf(accessAlertHash(AccessRequestVisit(scopeKey, "gone", 1UL)))
        val partial = plan(page(request(), more = "next"), alerted, setOf(tag))
        assertTrue(partial.withdraw.isEmpty())
        assertEquals(alerted, partial.alerted)
        assertEquals(1, partial.post.size)

        val decided = request(id = "gone", state = MobileDeviceAccessState.REFUSED)
        val proven = plan(page(request(), decided, more = "next"), alerted, setOf(tag))
        assertEquals(setOf(tag), proven.withdraw)
        assertTrue(proven.alerted.isEmpty())
        assertEquals(setOf(tag), plan(page(decided), alerted, setOf(tag)).withdraw)
    }

    @Test fun anotherServerOrALostRoleWithdrawsEverything() {
        val foreign = accessNoticeTag("scope-other", "request")
        val mine = accessNoticeTag(scopeKey, "request")
        assertEquals(setOf(foreign), plan(page(request(), more = "next"), shown = setOf(foreign, mine)).withdraw)
        val lost = plan(page(request(), owner = false), shown = setOf(foreign, mine))
        assertEquals(setOf(foreign, mine), lost.withdraw)
        assertTrue(lost.post.isEmpty())
    }

    @Test fun aNoticeRevealsNothingAndOpensOnce() {
        val state = WorkspaceState(profile = profile, setupPending = false)
        val scope = checkNotNull(accessScope(state))
        val raw = checkNotNull(state.sessionSourceKey())
        val id = "0123456789abcdef0123456789abcdef"
        val tag = accessNoticeTag(scope, id)
        val visit = AccessRequestVisit(scope, id, 1UL)
        val links = AlertNavigation<String, AccessRequestVisit>("access", 64)
        val link = links.issue(tag, visit)
        for (text in listOf(tag, link, accessAlertHash(visit))) {
            for (secret in listOf(id, "Private name", raw, "server-node", "Fixture")) assertFalse(secret in text)
        }
        assertEquals(visit, links.consume(link))
        assertNull(links.consume(link))
        val withdrawn = links.issue(tag, visit)
        links.withdraw(tag)
        assertNull(links.consume(withdrawn))

        assertNull(accessScope(state.copy(local = true)))
        assertNull(accessScope(WorkspaceState()))
        // Loading the core must not change the key.
        assertEquals(scope, accessScope(state.copy(deviceNodeId = "phone-own")))
        assertNotEquals(scope, accessScope(state.copy(profile = profile.copy(serverNodeId = "server-other"))))
    }

    @Test fun anEndedRoleNeedsTheSameDeviceAndAPastEnd() {
        val memory = AccessMemory("phone-own", owner = false, roleEnd = 100L)
        assertEquals(100L, endedRole(memory, "phone-own", 100L))
        assertNull(endedRole(memory, "phone-own", 99L))
        assertNull(endedRole(memory, "phone-other", 200L))
        assertNull(endedRole(memory, null, 200L))
        assertNull(endedRole(memory.copy(roleEnd = null), "phone-own", 200L))
        assertNull(endedRole(null, "phone-own", 200L))
        assertNull(endedRole(null, null, 200L))
    }

    @Test fun theOwnerMarkerNeedsNoLoadedCore() {
        val memory = AccessMemory("phone-own", owner = true, roleEnd = null)
        assertTrue(knownOwner(memory, null))
        assertTrue(knownOwner(memory, "phone-own"))
        assertFalse(knownOwner(memory, "phone-other"))
        assertFalse(knownOwner(memory.copy(owner = false), null))
        assertFalse(knownOwner(null, null))
        for (damaged in listOf(null, "", "1\nphone", "2\nphone\n1\n-", "1\nphone\n2\n-", "1\nphone\n1\nsoon")) {
            assertNull("$damaged", decodeAccessMemory(damaged))
        }
    }

    // Starting without the user

    @Test fun everyConditionAloneKeepsTheCheckFromConnecting() {
        val state = WorkspaceState(profile = profile, setupPending = false)
        fun allowed(
            auto: Boolean = true, manual: Boolean = false, wanted: Boolean = true, route: Boolean = true,
            now: WorkspaceState = state,
        ) = accessCheckAllowed(auto, manual, wanted, route, now)
        assertTrue(allowed())
        assertFalse(allowed(auto = false))
        assertFalse(allowed(manual = true))
        assertFalse(allowed(wanted = false))
        assertFalse(allowed(route = false))
        assertFalse(allowed(now = state.copy(setupPending = true)))
        assertFalse(allowed(now = state.copy(profile = null)))
        assertFalse(allowed(now = state.copy(phase = ConnectionPhase.CONNECTED)))
        assertFalse(allowed(now = state.copy(phase = ConnectionPhase.CONNECTING)))
        assertFalse(allowed(now = state.copy(stopping = true)))
        assertFalse(allowed(now = state.copy(phase = ConnectionPhase.REVOKED)))
    }

    @Test fun onlyARestartOfASetUpPhoneConnects() {
        val boot = "android.intent.action.BOOT_COMPLETED"
        assertTrue(connectionBootAllowed(boot, auto = true, manualDisconnect = false, hasProfile = true))
        assertTrue(connectionBootAllowed("android.intent.action.MY_PACKAGE_REPLACED", true, false, true))
        assertFalse(connectionBootAllowed(null, true, false, true))
        assertFalse(connectionBootAllowed("android.intent.action.MAIN", true, false, true))
        assertFalse(connectionBootAllowed(boot, auto = false, manualDisconnect = false, hasProfile = true))
        assertFalse(connectionBootAllowed(boot, auto = true, manualDisconnect = true, hasProfile = true))
        assertFalse(connectionBootAllowed(boot, auto = true, manualDisconnect = false, hasProfile = false))
    }

    @Test fun anAdoptedConnectionIsNeverClosed() {
        val lease = AccessCheckLease()
        assertFalse(lease.beginClose())
        assertFalse(lease.closing.value)

        lease.open()
        lease.adopt()
        assertFalse(lease.beginClose())
        assertFalse(lease.closing.value)

        // Too late to keep it: the new connect waits until closing is over.
        lease.open()
        assertTrue(lease.beginClose())
        lease.adopt()
        assertTrue(lease.closing.value)
        lease.closed()
        assertFalse(lease.closing.value)

        // An old adoption does not count for the next check.
        lease.open()
        assertTrue(lease.held)
        assertTrue(lease.beginClose())
    }

    // Entries and manifest

    @Test fun bothEntriesAreAlwaysThere() {
        val ready = WorkspaceState(profile = profile, setupPending = false)
        for (state in listOf(
            WorkspaceState(), ready, ready.copy(phase = ConnectionPhase.CONNECTED), ready.copy(stopping = true),
            WorkspaceState(setupPending = false),
        )) assertEquals(listOf(AccessEntry.Devices, AccessEntry.Join), connectionAccessEntries(state).map { it.first })
        assertEquals(AccessPage.Requests, AccessEntry.Devices.page)
        assertEquals(AccessPage.Join, AccessEntry.Join.page)
        assertEquals(listOf(true, true), connectionAccessEntries(ready).map { it.second })
        assertEquals(
            listOf(true, false), connectionAccessEntries(ready.copy(phase = ConnectionPhase.CONNECTED)).map { it.second },
        )
        assertEquals(listOf(false, true), connectionAccessEntries(WorkspaceState(setupPending = false)).map { it.second })
    }

    @Test fun anUnknownActionOpensOnlyTheList() {
        assertEquals(AccessPage.Join, accessPage(ConnectWithOwnerAction))
        for (action in listOf(null, "", "android.intent.action.VIEW", OpenAccessRequestAction, OpenAccessRequestsAction)) {
            assertEquals(AccessPage.Requests, accessPage(action))
        }
    }

    private fun Element.all(tag: String): List<Element> =
        getElementsByTagName(tag).let { nodes -> (0 until nodes.length).map { nodes.item(it) as Element } }

    @Test fun nothingNewIsOpenToOtherApps() {
        val manifest = DocumentBuilderFactory.newInstance().newDocumentBuilder()
            .parse(File("src/main/AndroidManifest.xml")).documentElement
        fun component(tag: String, name: String) =
            manifest.all(tag).single { it.getAttribute("android:name") == name }
                .also { assertEquals(name, "false", it.getAttribute("android:exported")) }
        val activity = component("activity", ".AccessRequestsActivity")
        assertEquals("true", activity.getAttribute("android:excludeFromRecents"))
        assertTrue(activity.all("intent-filter").isEmpty())
        val job = component("service", ".AccessRequestCheckJob")
        assertEquals("android.permission.BIND_JOB_SERVICE", job.getAttribute("android:permission"))
        val receiver = component("receiver", ".ConnectionBootReceiver")
        assertEquals(
            setOf("android.intent.action.BOOT_COMPLETED", "android.intent.action.MY_PACKAGE_REPLACED"),
            receiver.all("action").map { it.getAttribute("android:name") }.toSet(),
        )
    }

    // The repeated request of a new phone

    @Test fun theOpenRequestIsNamedOnlyWhenTheServerOffersIt() {
        assertEquals("id", joinResume(true, "id"))
        for (offer in listOf(null, false, "true", 1)) assertNull("$offer", joinResume(offer, "id"))
    }

    @Test fun onlyTheNamedRequestCanEnd() {
        fun rejected(code: Int) = AdminServiceException(R.string.chat_screen_admin_rejected, "fixture", code)
        val busy = AdminServiceException(R.string.chat_screen_admin_too_many_requests, "fixture")
        assertSame(JoinAnswer.Ended, joinFailure(rejected(400), resumed = true))
        assertSame(JoinAnswer.NoAnswer, joinFailure(rejected(400), resumed = false))
        assertSame(JoinAnswer.NoAnswer, joinFailure(rejected(500), resumed = true))
        for (resumed in listOf(true, false)) assertSame(JoinAnswer.Waiting, joinFailure(busy, resumed))
    }

    // Texts

    private fun texts(file: File): List<Pair<String, String>> {
        val nodes = DocumentBuilderFactory.newInstance().newDocumentBuilder().parse(file).documentElement.childNodes
        return (0 until nodes.length).mapNotNull { nodes.item(it) as? Element }
            .map { it.getAttribute("name") to it.textContent }
    }

    @Test fun everyLanguageHasTheSameAccessTexts() {
        val name = "device_access_strings.xml"
        val expected = texts(File("src/main/res/values/$name")).map { it.first }.toSet()
        assertTrue("No texts found", expected.isNotEmpty())
        for (folder in listOf("values", "values-de", "values-es", "values-fr")) {
            val entries = texts(File("src/main/res/$folder/$name"))
            assertEquals("$folder duplicates", entries.size, entries.toMap().size)
            assertEquals(folder, expected, entries.toMap().keys)
            for ((key, text) in entries) {
                assertTrue("$folder $key prefix", key.startsWith("device_access_"))
                assertTrue("$folder $key is blank", text.isNotBlank())
                assertTrue("$folder $key has a raw apostrophe", '\'' !in text)
            }
            val elsewhere = File("src/main/res/$folder").listFiles().orEmpty()
                .filter { it.extension == "xml" && it.name != name }.flatMap(::texts).map { it.first }.toSet()
            assertEquals("$folder names used twice", emptySet<String>(), expected intersect elsewhere)
        }
    }
}
