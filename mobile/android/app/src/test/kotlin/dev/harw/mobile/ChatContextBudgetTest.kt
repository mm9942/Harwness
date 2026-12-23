package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.ManageCommand
import uniffi.harw_mobile_ffi.ManageEffect
import uniffi.harw_mobile_ffi.ManageOrigin
import uniffi.harw_mobile_ffi.ManageRunResult
import uniffi.harw_mobile_ffi.MobileContextCompaction
import uniffi.harw_mobile_ffi.MobileTier

class ChatContextBudgetTest {
    private val answer = """
        {"v":1,"window_tokens":200000,"threshold_tokens":120000,"default_threshold_tokens":140000,
         "reserve_tokens":8000,"compact_percent_min":30,"compact_percent_max":70,
         "limits":{"turn_rounds":5,"turn_tokens":null,"turn_minutes":10,"agents_tokens":null,"compact_percent":60},
         "ceilings":{"turn_rounds":20,"turn_tokens":64000,"turn_minutes":null},
         "used":{"turn_rounds":0,"turn_tokens":1200,"turn_seconds":61,"agents_tokens":null},
         "last_compaction":{"tokens_before":9000,"tokens_after":3000,"summarized":true},
         "compacting":false,"running":false,"delegation":true}
    """.trimIndent()

    private fun result(ok: Boolean = true, data: String? = null, text: String = "") = ManageRunResult(
        ok = ok, text = text, dataJson = data, dataTruncated = false,
        effect = if (ok) ManageEffect.STAGED else ManageEffect.REFUSED, reasonCode = null, stepup = null,
    )

    private fun command(name: String, usage: String, remote: Boolean = true, available: Boolean = true) = ManageCommand(
        name = name, aliases = emptyList(), summary = "", usage = usage, domain = "session",
        permission = MobileTier.OPERATOR, busy = "immediate", origin = ManageOrigin.OPERATION,
        remote = remote, available = available, reason = null, reasonCode = null, subcommands = emptyList(),
    )

    private fun compacted(before: ULong?, after: ULong?, latest: Boolean = true) = MobileContextCompaction(
        itemsBefore = 9u, itemsAfter = 3u, tokensBefore = before, tokensAfter = after,
        summarized = true, elidedResults = 0u, latest = latest,
    )

    private fun ChatBudgetState.start(kind: ChatBudgetRunKind, event: MobileContextCompaction? = null, failure: String? = null) =
        requireNotNull(begin(kind, "session-a", 5L, event, failure))

    private fun ChatBudgetState.load(json: String = answer) =
        finish(start(ChatBudgetRunKind.Show), 5L, result(data = json))

    @Test
    fun readsEveryFieldAndKeepsZeroApartFromUnknown() {
        val data = requireNotNull(parseChatBudget(answer))
        assertEquals(200_000L, data.windowTokens)
        assertEquals(mapOf(ChatBudgetKey.Rounds to 5L, ChatBudgetKey.Minutes to 10L, ChatBudgetKey.Compact to 60L), data.limits)
        assertEquals(mapOf(ChatBudgetKey.Rounds to 20L, ChatBudgetKey.Tokens to 64_000L), data.ceilings)
        assertEquals(0L, data.usedRounds)
        assertNull(data.usedAgentsTokens)
        assertEquals(ChatBudgetCompaction(9_000, 3_000, true), data.lastCompaction)
        assertEquals(false, data.compacting)
        assertEquals(true, data.delegation)
        // 61 seconds are two started minutes; the output ceiling never bounds the counted tokens.
        assertEquals(2L, chatBudgetUsed(ChatBudgetKey.Minutes, data))
        assertEquals(5L, chatBudgetBound(ChatBudgetKey.Rounds, data))
        assertNull(chatBudgetBound(ChatBudgetKey.Tokens, data))
    }

    @Test
    fun missingAndBrokenFieldsAreUnknown() {
        assertEquals(ChatBudgetData(), parseChatBudget("""{"v":1}"""))
        assertEquals(
            ChatBudgetData(),
            parseChatBudget(
                """{"v":1,"window_tokens":-1,"threshold_tokens":1.5,"reserve_tokens":"9","limits":[],"used":null,
                    "ceilings":{"turn_rounds":true},"last_compaction":null,"compacting":"no",
                    "compact_percent_min":80,"compact_percent_max":20}""",
            ),
        )
        for (broken in listOf(null, "", "null", "[]", "{", """{"v":2}""", """{"window_tokens":1}""")) {
            assertNull(parseChatBudget(broken))
        }
    }

    @Test
    fun buildsOneLineInAFixedOrder() {
        assertNull(chatBudgetSetLine(emptyMap()))
        assertEquals(
            "/budget set rounds=5 compact=default",
            chatBudgetSetLine(linkedMapOf(ChatBudgetKey.Compact to null, ChatBudgetKey.Rounds to 5L)),
        )
        assertEquals(
            "/budget set tokens=10000 minutes=1 agents=100000000",
            chatBudgetSetLine(linkedMapOf(
                ChatBudgetKey.Agents to 100_000_000L, ChatBudgetKey.Minutes to 1L, ChatBudgetKey.Tokens to 10_000L,
            )),
        )
        assertEquals("/budget show", ChatBudgetShowLine)
        assertEquals("/budget reset", ChatBudgetResetLine)
        assertEquals("/compact", ChatCompactLine)
    }

    @Test
    fun sendsOnlyChangedValuesWithinTheKnownRange() {
        val data = requireNotNull(parseChatBudget(answer))
        assertEquals(
            mapOf(ChatBudgetKey.Minutes to null, ChatBudgetKey.Tokens to 20_000L),
            chatBudgetChanges(
                mapOf(ChatBudgetKey.Rounds to "5", ChatBudgetKey.Minutes to "", ChatBudgetKey.Tokens to "20000",
                    ChatBudgetKey.Agents to ""),
                data,
            ),
        )
        assertNull(chatBudgetChanges(mapOf(ChatBudgetKey.Rounds to "21"), data))
        assertNull(chatBudgetChanges(mapOf(ChatBudgetKey.Tokens to "9999"), data))
        assertNull(chatBudgetChanges(mapOf(ChatBudgetKey.Agents to "100000001"), data))
        // Without the host's answer only the fixed range is known.
        assertEquals(ChatBudgetInput.Value(21), chatBudgetInput(ChatBudgetKey.Rounds, "21", null))
        assertEquals(ChatBudgetInput.Invalid, chatBudgetInput(ChatBudgetKey.Rounds, "0", null))
    }

    @Test
    fun offersOnlyWhatTheHostAdvertisesForThisConnection() {
        assertEquals(ChatBudgetAccess(compact = false, show = false, change = false), chatBudgetAccess(emptyList()))
        assertEquals(
            ChatBudgetAccess(compact = false, show = true, change = false),
            chatBudgetAccess(listOf(command("budget", " /budget show "), command("compact", "/compact", available = false))),
        )
        assertEquals(
            ChatBudgetAccess(compact = true, show = true, change = true),
            chatBudgetAccess(listOf(command("compact", "/compact"), command("budget", "/budget [show | set | reset]"))),
        )
        assertEquals(
            ChatBudgetAccess(compact = false, show = false, change = false),
            chatBudgetAccess(listOf(
                command("compact", "/compact", remote = false), command("budget", "/budget", remote = false),
            )),
        )
    }

    @Test
    fun aSecondCommandWaitsAndALateAnswerIsIgnored() {
        val budget = ChatBudgetState()
        val first = budget.start(ChatBudgetRunKind.Change)
        assertNull(budget.begin(ChatBudgetRunKind.Compact, "session-a", 5L))
        budget.finish(first, 6L, result(data = answer))
        assertSame(first, budget.pending)
        assertNull(budget.data)

        budget.connectionChanged(online = true, generation = 6L)
        assertNull(budget.pending)
        assertEquals(ChatBudgetNotice.Unknown, budget.notice)
        val reload = budget.reload
        assertTrue(reload > 0)
        budget.finish(first, 5L, result(data = answer))
        assertNull(budget.data)
        assertEquals(ChatBudgetNotice.Unknown, budget.notice)

        // A lost read is no uncertain change.
        val other = ChatBudgetState()
        other.start(ChatBudgetRunKind.Show)
        other.connectionChanged(online = false, generation = 5L)
        assertNull(other.pending)
        assertNull(other.notice)
    }

    @Test
    fun aMissingAnswerIsUnknownForChangesAndAFailureForReads() {
        for (kind in listOf(ChatBudgetRunKind.Compact, ChatBudgetRunKind.Change)) {
            val budget = ChatBudgetState()
            budget.finish(budget.start(kind), 5L, null)
            assertEquals(ChatBudgetNotice.Unknown, budget.notice)
            assertEquals(1, budget.reload)
            assertFalse(budget.compacting)
        }
        val budget = ChatBudgetState()
        budget.finish(budget.start(ChatBudgetRunKind.Show), 5L, null)
        assertEquals(ChatBudgetLoadFailure(null), budget.loadFailure)
        assertNull(budget.notice)
        budget.finish(budget.start(ChatBudgetRunKind.Show), 5L, result(ok = false, text = "Refused"))
        assertEquals(ChatBudgetLoadFailure("Refused"), budget.loadFailure)
        budget.load()
        assertNull(budget.loadFailure)
        assertNotNull(budget.data)
    }

    @Test
    fun savingKeepsRefusedInputAndTakesTheNewValuesFromTheAnswer() {
        val budget = ChatBudgetState()
        budget.edit(ChatBudgetKey.Rounds, "7")
        budget.load()
        assertEquals(mapOf(ChatBudgetKey.Rounds to "7"), budget.edits)
        budget.finish(budget.start(ChatBudgetRunKind.Change), 5L, result(ok = false, text = "Refused"))
        assertEquals(ChatBudgetNotice.Refused("Refused"), budget.notice)
        assertEquals(mapOf(ChatBudgetKey.Rounds to "7"), budget.edits)
        val changed = answer.replace("\"turn_rounds\":5", "\"turn_rounds\":7")
        budget.finish(budget.start(ChatBudgetRunKind.Change), 5L, result(data = changed))
        assertEquals(ChatBudgetNotice.AppliesNext, budget.notice)
        assertTrue(budget.edits.isEmpty())
        assertEquals(7L, budget.data?.limits?.get(ChatBudgetKey.Rounds))
    }

    @Test
    fun anAcceptedCompactionEndsOnlyWithANewReport() {
        val old = compacted(9_000uL, 3_000uL)
        val budget = ChatBudgetState()
        budget.load()
        budget.finish(budget.start(ChatBudgetRunKind.Compact, old, "old"), 5L, result())
        assertTrue(budget.compacting)
        assertNull(budget.begin(ChatBudgetRunKind.Compact, "session-a", 5L))
        // The old one after a later round is not a new one.
        budget.observe(old.copy(latest = false), "old")
        budget.load(answer.replace("\"compacting\":false", "\"compacting\":true"))
        assertNotNull(budget.compaction)
        budget.load(answer.replace("\"tokens_before\":9000,\"tokens_after\":3000", "\"tokens_before\":8000,\"tokens_after\":2000"))
        assertFalse(budget.compacting)
        assertEquals(ChatBudgetNotice.Compacted("8000", "2000"), budget.notice)
    }

    @Test
    fun theEventAloneEndsACompactionAndUnknownSizesStayUnknown() {
        val budget = ChatBudgetState()
        budget.finish(budget.start(ChatBudgetRunKind.Compact), 5L, result())
        budget.observe(compacted(null, 2_000uL), null)
        assertNull(budget.compaction)
        assertEquals(ChatBudgetNotice.Compacted(null, "2000"), budget.notice)
    }

    @Test
    fun aCompactionWithoutAReportNamesTheNewError() {
        val budget = ChatBudgetState()
        budget.load()
        budget.finish(budget.start(ChatBudgetRunKind.Compact, failure = "old"), 5L, result())
        budget.observe(null, "Nichts zu verdichten")
        assertNotNull(budget.compaction)
        budget.load()
        assertEquals(ChatBudgetNotice.NoCompaction("Nichts zu verdichten"), budget.notice)

        val silent = ChatBudgetState()
        silent.load()
        silent.finish(silent.start(ChatBudgetRunKind.Compact, failure = "old"), 5L, result())
        silent.observe(null, "old")
        silent.load()
        assertEquals(ChatBudgetNotice.NoCompaction(null), silent.notice)
    }

    @Test
    fun contextWindowInputAcceptsTheStoredRangeOnly() {
        assertEquals(ContextWindowInput.Automatic, contextWindowInput(""))
        assertEquals(ContextWindowInput.Invalid, contextWindowInput("4095"))
        assertEquals(ContextWindowInput.Tokens(4_096uL), contextWindowInput("4096"))
        assertEquals(ContextWindowInput.Tokens(2_000_000uL), contextWindowInput("2000000"))
        assertEquals(ContextWindowInput.Invalid, contextWindowInput("2000001"))
    }
}
