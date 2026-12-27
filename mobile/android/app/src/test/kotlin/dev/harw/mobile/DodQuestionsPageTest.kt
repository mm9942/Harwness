package dev.harw.mobile

import java.io.File
import javax.xml.parsers.DocumentBuilderFactory
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.w3c.dom.Element
import uniffi.harw_mobile_ffi.MobileDodAnswer
import uniffi.harw_mobile_ffi.MobileDodAnswerReceipt
import uniffi.harw_mobile_ffi.MobileDodAnswerRequest
import uniffi.harw_mobile_ffi.MobileDodDefenseAction
import uniffi.harw_mobile_ffi.MobileDodDefenseAuditState
import uniffi.harw_mobile_ffi.MobileDodDefenseOutcome
import uniffi.harw_mobile_ffi.MobileDodDispatcher
import uniffi.harw_mobile_ffi.MobileDodDisposition
import uniffi.harw_mobile_ffi.MobileDodFinding
import uniffi.harw_mobile_ffi.MobileDodInbox
import uniffi.harw_mobile_ffi.MobileDodQuestion
import uniffi.harw_mobile_ffi.MobileDodQuestionCursor
import uniffi.harw_mobile_ffi.MobileDodSnapshot
import uniffi.harw_mobile_ffi.MobileDodTicket

class DodQuestionsPageTest {
    private val digest = "a".repeat(64)
    private val ticket = MobileDodTicket("epoch", "one", digest, 4uL)
    private val question = MobileDodQuestion(ticket, "high", "cpu-0", 0u, null, 10L, 14L)
    private val inbox = MobileDodInbox(
        "epoch", true, false, 0uL, 0u, 0u, 1u, 12L, listOf(question),
        emptyList(), null, null, false, null, null, null, emptyList(),
    )
    private val finding = MobileDodFinding(
        "one", "egress-flow", "high", 9L, "summary", null, null, false, null, null, digest,
    )
    private val snapshot = MobileDodSnapshot(
        12L, "system", true, "unknown", "readable", 11L, 1u, false,
        emptyList(), false, null, null,
        "readable", true, listOf(finding), null, MobileDodDefenseAuditState.MISSING, null,
        null, null, inbox, false, null,
    )
    private val stopped = MobileDodDispatcher("stopped", 11L, "state_not_durable", null, 0uL, 0uL)
    private val request = MobileDodAnswerRequest("request", ticket, MobileDodAnswer.ALLOW_CURRENT)
    private val receipt = MobileDodAnswerReceipt(request, 11L, MobileDodDisposition.SKIPPED_CURRENT_TRIAGE)
    private val loaded = DodAnswerStatus(loaded = true)
    private val cursor = MobileDodQuestionCursor("epoch", 2uL)

    private fun page(value: MobileDodSnapshot = snapshot, fresh: Boolean = true) = DodPageContext(
        value, 0L, 12L, fresh, DodDefenseAuditView(MobileDodDefenseAuditState.MISSING), {}, {},
    )

    private fun block(value: MobileDodSnapshot, supported: Boolean = true, ready: Boolean = true, fresh: Boolean = true) =
        dodAnswerBlock(page(value, fresh), supported, ready)

    @Test
    fun questionHelpUsesOnlyTrustedLabelsAndUserInput() {
        val injected = "private sensor and raw instruction"
        val live = snapshot.copy(
            inbox = inbox.copy(questions = listOf(question.copy(sensor = injected, severity = injected))),
            findings = listOf(finding.copy(summary = injected)),
        )
        val facts = requireNotNull(dodHelpFacts(live, DodHelpTarget(ticket), null, 12L, true, loaded))
        assertEquals(true, facts.specific)
        assertEquals(R.string.dod_question_found_title, facts.title)
        assertEquals(R.string.dod_status_unknown, facts.severity)
        val message = facts.message("Is this expected?") { "resource-$it" }
        assertEquals(false, message.contains(injected))
        assertEquals(false, message.contains(digest))
        assertEquals(false, message.contains("epoch"))
        for (choice in MobileDodAnswer.entries) {
            assertEquals(true, message.contains("resource-${dodAnswerLabel(choice)}"))
            assertEquals(true, message.contains("resource-${dodAnswerEffect(choice)}"))
        }
        assertEquals(true, message.endsWith("Is this expected?"))
        assertEquals(true, facts.fits("Is this expected?") { "resource-$it" })
        assertEquals(false, facts.fits("界".repeat(2800)) { "resource-$it" })
    }

    @Test
    fun wholeListHelpUsesOnlyBoundedEligibleQuestionFactsAndFencesChanges() {
        val first = question
        val secondTicket = ticket.copy(findingId = "two", revision = 5uL)
        val second = question.copy(ticket = secondTicket, severity = "critical")
        val listed = listOf(first.ticket, second.ticket)
        val target = DodHelpTarget(null, listed, dodHelpListKey("egress", DodInboxFilter.Open))
        val base = snapshot.copy(inbox = inbox.copy(questions = listOf(first, second)))
        val facts = requireNotNull(dodHelpFacts(base,
            target, null, 12L, true, loaded))
        val message = facts.message("Explain these") { "resource-$it" }
        assertFalse(facts.specific)
        assertEquals(2, facts.questions.size)
        assertTrue(message.contains("resource-${R.string.dod_question_found_title}"))
        assertTrue(message.contains("resource-${R.string.dod_question_found_meaning}"))
        assertTrue(message.contains("resource-${R.string.dod_status_critical}"))
        assertFalse(message.contains(digest))
        assertFalse(message.contains("epoch"))
        assertFalse(message.contains("cpu-0"))

        val nine = (1..9).map { index -> question.copy(ticket = ticket.copy(revision = index.toULong())) }
        val capped = requireNotNull(dodHelpFacts(snapshot.copy(inbox = inbox.copy(questions = nine)),
            DodHelpTarget(null, nine.map { it.ticket }, target.listKey), null, 12L, true, loaded))
        assertEquals(9, capped.questionTotal)
        assertEquals(8, capped.questions.size)
        assertTrue(capped.summary { "resource-$it" }.contains("8 / 9"))
        val lines = capped.summary { "resource-$it" }.lines()
        assertEquals(8, lines.count { it.startsWith("resource-${R.string.dod_question_severity} · ") })
        assertEquals(8, lines.count { it == "resource-${R.string.dod_question_found_meaning}" })
        assertEquals(null, dodHelpFacts(base.copy(inbox = base.inbox?.copy(ownerEpoch = "other")),
            target, null, 12L, true, loaded))

        val changedStatus = requireNotNull(dodHelpFacts(base.copy(inbox = inbox.copy(questions = listOf(first.copy(severity = "low"), second))),
            target, null, 12L, true, loaded))
        assertNotEquals(facts.fence, changedStatus.fence)
        val changedAuthorization = requireNotNull(dodHelpFacts(base, target, null, 12L, false, loaded))
        assertNotEquals(facts.fence, changedAuthorization.fence)
        val changedListTarget = DodHelpTarget(null, listed, dodHelpListKey("different", DodInboxFilter.Open))
        val changedList = requireNotNull(dodHelpFacts(base, changedListTarget, null, 12L, true, loaded))
        assertNotEquals(facts.fence, changedList.fence)
        assertNotEquals(target.listKey, dodHelpListKey("different", DodInboxFilter.Open))
        assertNotEquals(target.listKey, dodHelpListKey("egress", DodInboxFilter.All))
        assertEquals(null, dodHelpFacts(snapshot, DodHelpTarget(null, listed), null, 12L, true, loaded))
    }

    @Test
    fun questionHelpCannotFollowAnotherOwnerRevisionOrAmbiguousEntry() {
        fun help(value: MobileDodInbox?) = dodHelpFacts(snapshot.copy(inbox = value), DodHelpTarget(ticket), null, 12L, true, loaded)
        assertEquals(null, help(null))
        assertEquals(null, help(inbox.copy(ownerEpoch = "other")))
        assertEquals(null, help(inbox.copy(questions = listOf(question.copy(ticket = ticket.copy(revision = 42uL))))))
        assertEquals(null, help(inbox.copy(questions = listOf(question, question))))
        assertEquals(null, help(inbox.copy(questions = emptyList())))
        val expired = requireNotNull(dodHelpFacts(snapshot, DodHelpTarget(ticket), null, 14L, true, loaded))
        assertEquals(true, expired.uncertain)
        assertEquals(true, R.string.dod_question_block_expired in expired.notices)
        val denied = requireNotNull(dodHelpFacts(snapshot, DodHelpTarget(ticket), null, 12L, false, loaded))
        assertEquals(true, R.string.dod_question_block_no_right in denied.notices)
    }

    @Test
    fun aDelayedListIsNeverReportedAsEmptyByTheAssistant() {
        val empty = inbox.copy(pendingTotal = 0u, questions = emptyList())
        fun general(value: MobileDodInbox?) = requireNotNull(
            dodHelpFacts(snapshot.copy(inbox = value), DodHelpTarget(null), null, 12L, false, loaded),
        )
        assertEquals(R.string.dod_question_empty_none, general(empty).title)
        val behind = general(empty.copy(sourceCurrent = false))
        assertEquals(false, behind.specific)
        assertEquals(true, behind.uncertain)
        assertEquals(R.string.dod_question_section, behind.title)
        assertEquals(true, R.string.dod_question_block_delayed in behind.notices)
        assertEquals(true, general(empty.copy(coverageGap = true)).uncertain)
        assertEquals(true, general(empty.copy(questionGap = true)).uncertain)
        assertEquals(true, general(null).uncertain)
        val aged = requireNotNull(
            dodHelpFacts(snapshot.copy(inbox = empty), DodHelpTarget(null), null, 60L, true, loaded),
        )
        assertTrue(aged.uncertain)
        assertTrue(R.string.dod_question_block_reloading in aged.notices)
        assertNotEquals(R.string.dod_question_empty_none, aged.title)
    }

    @Test
    fun everyAnswerAndEveryReceiptHasItsOwnEffect() {
        assertEquals(R.string.dod_question_effect_allow, dodAnswerEffect(MobileDodAnswer.ALLOW_CURRENT))
        assertEquals(R.string.dod_question_effect_low, dodAnswerEffect(MobileDodAnswer.TREAT_AS_LOW))
        assertEquals(R.string.dod_question_effect_normal, dodAnswerEffect(MobileDodAnswer.TREAT_NORMALLY))
        assertEquals(3, MobileDodAnswer.entries.map(::dodAnswerEffect).toSet().size)
        assertEquals(
            R.string.dod_decision_disposition_skipped, dodDispositionEffect(MobileDodDisposition.SKIPPED_CURRENT_TRIAGE),
        )
        assertEquals(R.string.dod_decision_disposition_queued, dodDispositionEffect(MobileDodDisposition.TRIAGE_QUEUED))
        assertEquals(
            R.string.dod_decision_disposition_not_queued, dodDispositionEffect(MobileDodDisposition.TRIAGE_NOT_QUEUED),
        )
        assertEquals(3, MobileDodDisposition.entries.map(::dodDispositionEffect).toSet().size)
    }

    @Test
    fun theSourceNeedsTheSameFindingAndTheSameRecord() {
        assertEquals(DodQuestionSource.Matched(finding), dodQuestionSource(snapshot, question))
        val reported = DodQuestionSource.Reported("cpu-0", 0u)
        for (other in listOf(
            snapshot.copy(findings = emptyList()),
            snapshot.copy(findings = listOf(finding.copy(recordDigest = "b".repeat(64)))),
            snapshot.copy(findings = listOf(finding.copy(recordDigest = null))),
            snapshot.copy(findings = listOf(finding.copy(id = "two"))),
            snapshot.copy(findings = listOf(finding, finding.copy(summary = "other"))),
            snapshot.copy(source = "fallback"),
            snapshot.copy(findingsState = "unreadable"),
        )) {
            assertNull(dodRecordedFinding(other, ticket.findingId, ticket.recordDigest))
            assertEquals(reported, dodQuestionSource(other, question))
        }
    }

    @Test
    fun userZeroIsNotAnUnknownUser() {
        val unmatched = snapshot.copy(findings = emptyList())
        assertEquals(0u, (dodQuestionSource(unmatched, question) as DodQuestionSource.Reported).uid)
        assertNull((dodQuestionSource(unmatched, question.copy(uid = null)) as DodQuestionSource.Reported).uid)
    }

    @Test
    fun aQuestionWithoutALoadedFindingKeepsItsLocalTitle() {
        for (rule in listOf(null, "egress-flow")) {
            assertEquals(R.string.dod_question_found_title, dodQuestionTitle(rule))
            assertEquals(R.string.dod_question_found_meaning, dodQuestionMeaning(rule))
        }
        assertEquals(dodRuleTitle("listener-new"), dodQuestionTitle("listener-new"))
        assertEquals(dodRuleMeaning("listener-new"), dodQuestionMeaning("listener-new"))
        assertNull(dodQuestionTitle("made-up"))
        assertNull(dodQuestionMeaning("made-up"))
    }

    @Test
    fun answersNeedEveryConditionOfThePage() {
        assertNull(block(snapshot))
        assertEquals(DodAnswerBlock.Stopped, block(snapshot.copy(dispatcher = stopped)))
        assertEquals(DodAnswerBlock.NoInbox, block(snapshot.copy(inbox = null)))
        assertEquals(DodAnswerBlock.Unverified, block(snapshot.copy(source = "fallback")))
        assertEquals(DodAnswerBlock.Unverified, block(snapshot.copy(healthStale = null)))
        assertEquals(DodAnswerBlock.NoRight, block(snapshot, supported = false))
        assertEquals(DodAnswerBlock.Stale, block(snapshot.copy(healthStale = true)))
        assertEquals(DodAnswerBlock.Delayed, block(snapshot.copy(inbox = inbox.copy(sourceCurrent = false))))
        assertEquals(DodAnswerBlock.Gap, block(snapshot.copy(inbox = inbox.copy(questionGap = true))))
        assertEquals(DodAnswerBlock.Reloading, block(snapshot, fresh = false))
        assertEquals(DodAnswerBlock.Reloading, block(snapshot, ready = false))
    }

    @Test
    fun theFirstReasonWins() {
        var value = snapshot.copy(
            dispatcher = stopped, source = "fallback", healthStale = true,
            inbox = inbox.copy(sourceCurrent = false, questionGap = true),
        )
        fun first(supported: Boolean = false) = block(value, supported, ready = false, fresh = false)
        assertEquals(DodAnswerBlock.Stopped, block(value.copy(inbox = null)))
        assertEquals(DodAnswerBlock.Stopped, first())
        value = value.copy(dispatcher = null)
        assertEquals(DodAnswerBlock.NoInbox, block(value.copy(inbox = null), supported = false))
        assertEquals(DodAnswerBlock.Unverified, first())
        value = value.copy(source = "system")
        assertEquals(DodAnswerBlock.NoRight, first())
        assertEquals(DodAnswerBlock.Stale, first(supported = true))
        value = value.copy(healthStale = false)
        assertEquals(DodAnswerBlock.Delayed, first(supported = true))
        value = value.copy(inbox = inbox.copy(questionGap = true))
        assertEquals(DodAnswerBlock.Gap, first(supported = true))
        value = value.copy(inbox = inbox)
        assertEquals(DodAnswerBlock.Reloading, first(supported = true))
    }

    @Test
    fun aQuestionIsAnsweredOnceAndOnlyInTime() {
        assertNull(dodQuestionBlock(question, null, loaded, 13L))
        assertEquals(DodAnswerBlock.Expired, dodQuestionBlock(question, null, loaded, 14L))
        assertEquals(DodAnswerBlock.Expired, dodQuestionBlock(question, null, loaded, 15L))
        for ((expected, status) in listOf(
            DodAnswerBlock.Unconfirmed to loaded.copy(unresolved = listOf(request)),
            DodAnswerBlock.Answered to loaded.copy(receipt = receipt),
            DodAnswerBlock.Busy to loaded.copy(sending = true),
            DodAnswerBlock.Busy to loaded.copy(checking = request),
            DodAnswerBlock.NotLoaded to DodAnswerStatus(),
            DodAnswerBlock.NotLoaded to DodAnswerStatus(messageRes = R.string.dod_status_answer_unknown),
            DodAnswerBlock.ReadFailed to DodAnswerStatus(messageRes = R.string.dod_status_answer_read_failed),
        )) {
            assertEquals(expected, dodQuestionBlock(question, null, status, 12L))
            assertFalse(status.mayAnswer(ticket))
        }
    }

    @Test
    fun anotherQuestionsAnswerDoesNotBlockThisOne() {
        val other = request.copy(requestId = "second", ticket = ticket.copy(revision = 5uL))
        val status = loaded.copy(unresolved = listOf(other), receipt = receipt.copy(request = other))
        assertNull(dodQuestionBlock(question, null, status, 12L))
    }

    @Test
    fun theStateOfTheQuestionIsNamedBeforeThatOfThePage() {
        val gap = DodAnswerBlock.Gap
        assertEquals(DodAnswerBlock.Expired, dodQuestionBlock(question, gap, loaded, 14L))
        assertEquals(DodAnswerBlock.Unconfirmed, dodQuestionBlock(question, gap, loaded.copy(unresolved = listOf(request)), 12L))
        assertEquals(DodAnswerBlock.Answered, dodQuestionBlock(question, gap, loaded.copy(receipt = receipt), 12L))
        assertEquals(gap, dodQuestionBlock(question, gap, loaded.copy(sending = true), 12L))
        // No reason of the page is ever dropped for a question that could be answered otherwise.
        for (reason in DodAnswerBlock.entries) assertEquals(reason, dodQuestionBlock(question, reason, loaded, 12L))
    }

    @Test
    fun everyReasonHasItsOwnText() {
        assertEquals(DodAnswerBlock.entries.size, DodAnswerBlock.entries.map { it.text }.toSet().size)
    }

    @Test
    fun onlyAServerThatNotifiesExplainsWhyItAsksNothing() {
        assertEquals(R.string.dod_question_notify_only, dodNotifyOnlyText("notify only: configured watch mode"))
        assertEquals(
            R.string.dod_question_notify_only,
            dodNotifyOnlyText("notify only: configured watch mode (no new answerable questions)"),
        )
        assertEquals(
            R.string.dod_question_notify_no_model, dodNotifyOnlyText("notify only: triage model is not configured"),
        )
        assertEquals(
            R.string.dod_question_notify_no_route,
            dodNotifyOnlyText("notify only: trusted Sentinel triage egress unavailable"),
        )
        for (status in listOf(
            "explicit triage route available", "explicit tool-free advisory route available",
            "observation source or durable owner unavailable", "dispatcher owner unavailable", null,
        )) assertNull(status, dodNotifyOnlyText(status))
    }

    @Test
    fun onlyACurrentInboxSaysThatNoQuestionIsOpen() {
        fun empty(value: MobileDodSnapshot, after: MobileDodQuestionCursor? = null) = dodInboxEmpty(page(value), after)
        val none = inbox.copy(questions = emptyList(), pendingTotal = 0u)
        val current = snapshot.copy(inbox = none)
        assertEquals(DodInboxEmpty(R.string.dod_question_empty_none, null), empty(current))
        assertEquals(
            DodInboxEmpty(R.string.dod_question_empty_none, R.string.dod_question_notify_only),
            empty(current.copy(ownerStatus = "notify only: configured watch mode")),
        )
        val missing = snapshot.copy(inbox = null)
        assertEquals(R.string.dod_question_block_no_inbox, empty(missing).text)
        assertEquals(R.string.dod_question_block_stopped, empty(missing.copy(dispatcher = stopped)).text)
        assertEquals(
            R.string.dod_notice_assessment_meaning, empty(missing.copy(ownerStatus = "dispatcher owner unavailable")).text,
        )
        for (unknown in listOf(
            empty(missing), empty(missing.copy(dispatcher = stopped)),
            empty(missing.copy(ownerStatus = "dispatcher owner unavailable")),
            empty(missing.copy(ownerStatus = "notify only: configured watch mode")),
            empty(current, cursor), empty(current.copy(inbox = none.copy(questionGap = true))),
            empty(current.copy(inbox = none.copy(pendingTotal = 2u))),
            empty(current.copy(inbox = none.copy(sourceCurrent = false))),
            empty(current.copy(inbox = none.copy(sourceCurrent = false), ownerStatus = "notify only: configured watch mode")),
            empty(current.copy(dispatcher = stopped)),
        )) assertNotEquals(R.string.dod_question_empty_none, unknown.title)
        assertEquals(R.string.dod_question_empty_page, empty(current, cursor).title)
        assertEquals(R.string.dod_question_empty_page_text, empty(current, cursor).text)
        assertEquals(
            R.string.dod_question_empty_page_more, empty(current.copy(inbox = none.copy(pendingTotal = 2u))).text,
        )
    }

    @Test
    fun suggestionsUsePlainWordsAndNeverGuess() {
        val ratings = listOf("benign", "suspicious", "confirmed", "unknown").map(::dodVerdictText)
        assertFalse(null in ratings)
        assertEquals(4, ratings.toSet().size)
        val steps = listOf("monitor", "escalate", "contain").map(::dodVerdictResponse)
        assertFalse(null in steps)
        assertEquals(3, steps.toSet().size)
        for (value in listOf("", "made-up", "Benign")) {
            assertNull(dodVerdictText(value))
            assertNull(dodVerdictResponse(value))
        }
    }

    @Test
    fun aNoticeAboutAnAutomaticCheckIsNotAPlainReport() {
        val reported = dodOutcomeText("notice")
        assertEquals(reported, dodEventText("notice", null))
        assertEquals(reported, dodEventText("notice", "listener-new"))
        for ((detail, text) in listOf(
            "triage-running" to R.string.dod_decision_event_started,
            "triage-verdict" to R.string.dod_look_outcome_verdict,
            "triage-verdict-recovered" to R.string.dod_look_outcome_verdict,
            "triage-failed" to R.string.dod_look_outcome_failed,
            "triage-unbound" to R.string.dod_look_outcome_failed,
            "triage-invalid" to R.string.dod_look_outcome_failed,
            "triage-egress-unavailable" to R.string.dod_look_outcome_failed,
            "legacy-attempt-unresolved" to R.string.dod_decision_event_interrupted,
            "normal-treatment-after-benign-verdict.1" to R.string.dod_decision_event_normal,
            "something-new" to R.string.dod_decision_event_recorded,
        )) {
            assertEquals(detail, text, dodEventText("notice", detail))
            assertNotEquals(detail, reported, dodEventText("notice", detail))
        }
        // The detail of another kind never changes its sentence.
        assertEquals(dodOutcomeText("queued"), dodEventText("queued", "triage-running"))
        assertEquals(dodOutcomeText("source_gap"), dodEventText("source-gap", "cursor-gap"))
        assertNull(dodEventText("made-up", null))
    }

    @Test
    fun protectionActionsAndResultsStayDistinct() {
        assertEquals(
            MobileDodDefenseAction.entries.size, MobileDodDefenseAction.entries.map(::dodProtectionAction).toSet().size,
        )
        assertEquals(
            MobileDodDefenseOutcome.entries.size, MobileDodDefenseOutcome.entries.map(::dodProtectionOutcome).toSet().size,
        )
        val executed = dodProtectionOutcome(MobileDodDefenseOutcome.RECORDED_EXECUTION)
        assertNotEquals(executed, dodProtectionOutcome(MobileDodDefenseOutcome.UNRESOLVED))
        assertNotEquals(executed, dodProtectionOutcome(MobileDodDefenseOutcome.RETIRED_UNRESOLVED))
    }

    private fun strings(folder: String): Map<String, String> {
        val root = DocumentBuilderFactory.newInstance().newDocumentBuilder()
            .parse(File("src/main/res/$folder/dod_questions_page.xml")).documentElement
        val entries = (0 until root.childNodes.length).mapNotNull { root.childNodes.item(it) as? Element }
        assertEquals("$folder repeats a name", entries.size, entries.map { it.getAttribute("name") }.toSet().size)
        return entries.associate { it.getAttribute("name") to it.textContent }
    }

    @Test
    fun everyLanguageHasTheSamePlainTexts() {
        val placeholder = Regex("""%[0-9]+[$][a-z]""")
        val internal = listOf(
            "triage", "dispatcher", "journal", "digest", "snapshot", "export", "sentinel", "cgroup", "egress",
            "loopback", "verdict",
        )
        val english = strings("values")
        assertTrue("dod_decision_suggestion_only" in english)
        for (folder in listOf("values", "values-de", "values-es", "values-fr")) {
            val texts = strings(folder)
            assertEquals(folder, english.keys, texts.keys)
            for ((name, text) in texts) {
                assertTrue("$folder $name is blank", text.isNotBlank())
                assertTrue("$folder $name has a foreign prefix", name.startsWith("dod_question_") || name.startsWith("dod_decision_"))
                assertEquals(
                    "$folder $name", placeholder.findAll(english.getValue(name)).map { it.value }.sorted().toList(),
                    placeholder.findAll(text).map { it.value }.sorted().toList(),
                )
                for (word in internal) assertFalse("$folder $name says $word", text.contains(word, ignoreCase = true))
            }
        }
    }
}
