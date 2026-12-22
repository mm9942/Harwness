package dev.harw.mobile

import java.io.File
import javax.xml.parsers.DocumentBuilderFactory
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.w3c.dom.Element
import uniffi.harw_mobile_ffi.MobileDodDefenseAuditState
import uniffi.harw_mobile_ffi.MobileDodDispatcher
import uniffi.harw_mobile_ffi.MobileDodDispatcherGap
import uniffi.harw_mobile_ffi.MobileDodInbox
import uniffi.harw_mobile_ffi.MobileDodSensor
import uniffi.harw_mobile_ffi.MobileDodSnapshot

class DodSourceStateTest {
    private val now = 100_000L
    private val written = now - 10L
    private val following = MobileDodDispatcher("following", null, null, null, 0uL, 0uL)
    private val open = MobileDodDispatcherGap(now - 900L, "missing_rows", 0uL, null, null)
    private val closed = open.copy(closedUnix = now - 800L)
    private val inbox = MobileDodInbox(
        "epoch", true, false, 0uL, 0u, 0u, 0u, now, emptyList(),
        emptyList(), null, null, false, null, null, null, emptyList(),
    )
    private val snapshot = MobileDodSnapshot(
        now, "system", true, "unknown", "readable", written, 1u, false,
        listOf(MobileDodSensor("cpu", "bound", null, 1uL, 1uL, "fixture")), false, null, null,
        "readable", true, emptyList(), null, MobileDodDefenseAuditState.MISSING, null,
        null, null, inbox, false, null, expectedSensors = listOf("cpu"), dispatcher = following,
    )
    private val old = snapshot.copy(dispatcher = null)

    private fun state(kind: DodSourceKind, rank: Int, reason: String? = null, since: Long? = null) =
        DodSourceState(kind, reason, since, rank)

    private val working = state(DodSourceKind.Working, DodRankNeutral)

    private fun stopped(stop: String?, since: Long? = now - 50L) = following.copy(state = "stopped", stop = stop, sinceUnix = since)

    private fun waiting(since: Long?) = snapshot.copy(dispatcher = following.copy(state = "waiting_for_source", sinceUnix = since))

    @Test
    fun aProvenCheckIsWorking() {
        assertEquals(listOf(working), dodSourceStates(snapshot, now))
        assertEquals(listOf(working), dodSourceStates(snapshot.copy(inbox = null), now))
        assertEquals(listOf(working), dodSourceStates(old, now))
    }

    @Test
    fun aMissingInstallationExplainsARefusedSource() {
        val missing = snapshot.copy(installed = false, source = "unverified", healthStale = null, healthWrittenUnix = null)
        val setup = state(DodSourceKind.NotSetUp, DodRankNeutral)
        assertEquals(listOf(setup), dodSourceStates(missing, now))
        assertEquals(listOf(setup), dodSourceStates(missing.copy(dispatcher = null, inbox = null), now))
        assertEquals(listOf(setup), dodSourceStates(missing.copy(dispatcher = stopped("source_refused")), now))
        assertEquals(
            listOf(state(DodSourceKind.Stopped, DodRankAction, "run_unsettled", now - 50L), setup),
            dodSourceStates(missing.copy(dispatcher = stopped("run_unsettled")), now),
        )
    }

    @Test
    fun aStoppedCheckIsRedEvenWithoutAnInbox() {
        val value = snapshot.copy(inbox = null, dispatcher = stopped("state_not_durable"))
        assertEquals(
            listOf(state(DodSourceKind.Stopped, DodRankAction, "state_not_durable", now - 50L)), dodSourceStates(value, now),
        )
        // An unknown start or reason stays unknown.
        assertEquals(
            listOf(state(DodSourceKind.Stopped, DodRankAction)),
            dodSourceStates(value.copy(dispatcher = stopped(null, null)), now),
        )
    }

    @Test
    fun stoppedAndStaleSensorsAreBothNamedRedFirst() {
        val value = snapshot.copy(dispatcher = stopped("run_unsettled"), healthStale = true)
        val stop = state(DodSourceKind.Stopped, DodRankAction, "run_unsettled", now - 50L)
        assertEquals(
            listOf(stop, state(DodSourceKind.HealthStale, DodRankAttention, since = written)), dodSourceStates(value, now),
        )
        val unverified = value.copy(source = "unverified")
        assertEquals(
            listOf(stop, state(DodSourceKind.Unverified, DodRankAttention, "source")), dodSourceStates(unverified, now),
        )
    }

    @Test
    fun aRefusedSourceIsNamedOnlyOnce() {
        val value = snapshot.copy(dispatcher = stopped("source_refused"), source = "unverified", healthStale = null)
        assertEquals(
            listOf(state(DodSourceKind.Stopped, DodRankAction, "source_refused", now - 50L)), dodSourceStates(value, now),
        )
        assertEquals(
            listOf(state(DodSourceKind.Unverified, DodRankAttention, "source")),
            dodSourceStates(value.copy(dispatcher = following), now),
        )
    }

    @Test
    fun waitingGetsWorseWithItsAge() {
        for ((age, rank) in listOf(
            0L to DodRankNeutral, 300L to DodRankNeutral, 301L to DodRankAttention,
            3600L to DodRankAttention, 3601L to DodRankAction,
        )) {
            val since = now - age
            assertEquals("$age", listOf(state(DodSourceKind.Waiting, rank, since = since)), dodSourceStates(waiting(since), now))
        }
        assertEquals(listOf(state(DodSourceKind.Starting, DodRankNeutral)), dodSourceStates(waiting(null), now))
        // The age also grows while the page stays open.
        assertEquals(DodRankAttention, dodSourceStates(waiting(now - 300L), now + 1L).single().rank)
    }

    @Test
    fun aHostClockSetBackLeavesTheTimeUnknown() {
        assertEquals(
            listOf(state(DodSourceKind.Waiting, DodRankNeutral, since = now + 60L)), dodSourceStates(waiting(now + 60L), now),
        )
        assertEquals(listOf(state(DodSourceKind.Waiting, DodRankAttention)), dodSourceStates(waiting(now + 61L), now))
    }

    @Test
    fun anUnknownStateIsNeverWorking() {
        for (value in listOf("unknown", "", "paused")) {
            assertEquals(
                listOf(state(DodSourceKind.Unverified, DodRankAttention, "state")),
                dodSourceStates(snapshot.copy(dispatcher = following.copy(state = value)), now),
            )
        }
    }

    @Test
    fun staleSensorsGetWorseAfterAnHour() {
        for ((age, rank) in listOf(3600L to DodRankAttention, 3601L to DodRankAction)) {
            val value = snapshot.copy(healthStale = true, healthWrittenUnix = now - age)
            assertEquals(listOf(state(DodSourceKind.HealthStale, rank, since = now - age)), dodSourceStates(value, now))
        }
    }

    @Test
    fun anUnknownAgeOfTheSensorDataIsSaid() {
        for (value in listOf(
            snapshot.copy(healthStale = null), snapshot.copy(healthWrittenUnix = null),
            snapshot.copy(healthWrittenUnix = 0L), snapshot.copy(healthWrittenUnix = now + 1L),
        )) assertEquals(
            listOf(state(DodSourceKind.Unverified, DodRankAttention, "health_age")), dodSourceStates(value, now),
        )
    }

    @Test
    fun openClosedAndUnrecordedGapsAreToldApart() {
        assertEquals(
            listOf(state(DodSourceKind.CatchingUp, DodRankAttention, "missing_rows", now - 900L)),
            dodSourceStates(snapshot.copy(dispatcher = following.copy(gap = open)), now),
        )
        val past = state(DodSourceKind.PastGap, DodRankNeutral, "missing_rows", now - 900L)
        assertEquals(listOf(working, past), dodSourceStates(snapshot.copy(dispatcher = following.copy(gap = closed)), now))
        val unrecorded = listOf(state(DodSourceKind.CatchingUp, DodRankAttention))
        assertEquals(unrecorded, dodSourceStates(snapshot.copy(inbox = inbox.copy(coverageGap = true)), now))
        assertEquals(unrecorded, dodSourceStates(snapshot.copy(inbox = null), now, inbox.copy(coverageGap = true)))
        // The page's own inbox is newer than the last one of the visit.
        assertEquals(listOf(working), dodSourceStates(snapshot, now, inbox.copy(coverageGap = true)))
    }

    @Test
    fun anOlderServerIsOnlyQuotedWithWhatItSays() {
        val outdated = listOf(state(DodSourceKind.LegacyOutdated, DodRankAttention))
        val lost = inbox.copy(sourceCurrent = false)
        val gap = inbox.copy(coverageGap = true)
        for (known in listOf(lost, gap)) {
            assertEquals(outdated, dodSourceStates(old.copy(inbox = known), now))
            assertEquals(outdated, dodSourceStates(old.copy(inbox = null), now, known))
        }
        assertEquals(listOf(working), dodSourceStates(old.copy(inbox = null), now, inbox))
        assertEquals(emptyList<DodSourceState>(), dodSourceStates(old.copy(inbox = null), now))
        assertEquals(
            listOf(state(DodSourceKind.NotSetUp, DodRankNeutral, "assessment")),
            dodSourceStates(old.copy(inbox = null, ownerStatus = "dispatcher owner unavailable"), now),
        )
    }

    @Test
    fun workingNeverStandsBesideAProblem() {
        val notYet = snapshot.copy(inbox = inbox.copy(sourceCurrent = false))
        assertEquals(listOf(state(DodSourceKind.Starting, DodRankNeutral)), dodSourceStates(notYet, now))
        assertEquals(
            listOf(state(DodSourceKind.HealthStale, DodRankAttention, since = written)),
            dodSourceStates(notYet.copy(healthStale = true), now),
        )
        for (value in listOf(
            snapshot.copy(healthStale = true), old.copy(healthStale = true), snapshot.copy(source = "unverified"),
            snapshot.copy(dispatcher = following.copy(gap = open)), waiting(now), waiting(null),
        )) assertTrue(dodSourceStates(value, now).none { it.kind == DodSourceKind.Working })
    }

    @Test
    fun everyProblemSaysWhatItMeansOrWhatToDo() {
        assertEquals(DodSourceKind.entries.size, DodSourceKind.entries.map { it.id }.toSet().size)
        for (kind in DodSourceKind.entries.filter { it.ordinal <= DodSourceKind.CatchingUp.ordinal }) {
            val problem = state(kind, DodRankAttention)
            assertNotNull("$kind", problem.advice)
            assertEquals(DodTone.Attention, problem.tone)
            assertEquals(DodTone.Action, problem.copy(rank = DodRankAction).tone)
        }
        assertEquals(DodTone.Good, working.tone)
        assertNull(working.advice)
        val delay = state(DodSourceKind.Waiting, DodRankNeutral)
        assertEquals(R.string.dod_notice_starting_title, delay.title)
        assertNull(delay.meaning)
        assertEquals(R.string.dod_notice_waiting_title, delay.copy(rank = DodRankAttention).title)
        assertEquals(
            R.string.dod_notice_stopped_storage_advice,
            state(DodSourceKind.Stopped, DodRankAction, "state_not_durable").advice,
        )
        assertEquals(DodNotificationKind.Coverage, state(DodSourceKind.HealthStale, DodRankAction).notification)
        assertEquals(DodNotificationKind.Dispatch, state(DodSourceKind.Stopped, DodRankAction).notification)
    }

    /** Strings by name, plural items by name and quantity. */
    private fun texts(folder: String): List<Pair<String, String>> {
        fun Element.elements() = (0 until childNodes.length).mapNotNull { childNodes.item(it) as? Element }
        return DocumentBuilderFactory.newInstance().newDocumentBuilder()
            .parse(File("src/main/res/$folder/dod_source_notice.xml")).documentElement.elements().flatMap { entry ->
                val name = entry.getAttribute("name")
                if (entry.tagName == "plurals") {
                    entry.elements().map { "$name:${it.getAttribute("quantity")}" to it.textContent }
                } else listOf(name to entry.textContent)
            }
    }

    @Test
    fun everyLanguageHasTheSameNoticeTexts() {
        val placeholder = Regex("""%[0-9]+[$][a-z]""")
        val internalWords = listOf(
            "journal", "dispatcher", "export", "snapshot", "verteiler", "distribuidor", "instantánea",
            "répartiteur", "instantané",
        )
        fun placeholders(text: String) = placeholder.findAll(text).map { it.value }.sorted().toList()
        val english = texts("values")
        val expected = english.toMap().mapValues { placeholders(it.value) }
        assertTrue("No texts found", english.isNotEmpty())
        assertEquals("A name is used twice", english.size, expected.size)
        for (folder in listOf("values", "values-de", "values-es", "values-fr")) {
            val entries = texts(folder)
            assertEquals(folder, english.map { it.first }.sorted(), entries.map { it.first }.sorted())
            for ((key, text) in entries) {
                assertTrue("$folder $key prefix", key.startsWith("dod_notice_"))
                assertTrue("$folder $key is blank", text.isNotBlank())
                assertEquals("$folder $key", expected[key], placeholders(text))
                assertTrue("$folder $key has a stray percent sign", '%' !in placeholder.replace(text, ""))
                for (word in internalWords) {
                    assertTrue("$folder $key contains $word", !text.contains(word, ignoreCase = true))
                }
            }
        }
    }
}
