package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNotSame
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.HandOffReceipt
import uniffi.harw_mobile_ffi.HandOffStage
import uniffi.harw_mobile_ffi.ManageEffect
import uniffi.harw_mobile_ffi.ManageRunResult
import uniffi.harw_mobile_ffi.MobileException
import uniffi.harw_mobile_ffi.OverviewAgentDef
import uniffi.harw_mobile_ffi.OverviewAgents
import uniffi.harw_mobile_ffi.OverviewSelectedAgent
import uniffi.harw_mobile_ffi.ServerProfile

class AgentStartTest {
    private val state = WorkspaceState(
        profile = ServerProfile(1u, "Office", "127.0.0.1:7410", "office", "abcd"),
        deviceNodeId = "phone-A", generation = 7L, setupPending = false,
        phase = ConnectionPhase.CONNECTED, overviewLink = "one", canCreate = true,
    )

    private fun def(name: String, role: String) =
        OverviewAgentDef(name, role, "About $name", null, "builtin", true, false)

    private fun offer(startable: List<String>, vararg selected: Pair<String, String>) = AgentOffer(
        true,
        OverviewAgents(
            emptyList(), listOf(def("lead", "root-orchestrator")), startable,
            selected.map { (session, agent) -> OverviewSelectedAgent(session, agent) },
        ),
    )

    private fun result(ok: Boolean, effect: ManageEffect, reason: String? = null, text: String = "host") =
        ManageRunResult(
            ok = ok, text = text, dataJson = null, dataTruncated = false,
            effect = effect, reasonCode = reason, stepup = null,
        )

    @Test fun standardComesFirstAndBothGroupsKeepTheHostOrder() {
        val library = listOf(
            def("coder", "worker"), def("lead", "root-orchestrator"), def("research", "child-orchestrator"),
            def("odd", "something-new"), def("analyst", "worker"),
        )
        val agents = startableAgents(listOf("research", "coder", "lead", "odd", "analyst"), library)
        assertEquals(listOf(null, "research", "lead", "coder", "odd", "analyst"), agents.choices)
        assertEquals(listOf("research", "lead"), agents.orchestrators.map { it.name })
        assertEquals("About coder", agents.more.first().description)
    }

    @Test fun onlyNamesOfTheHostAreOfferedAlsoWithoutALibraryEntry() {
        val agents = startableAgents(listOf("unlisted"), listOf(def("lead", "root-orchestrator")))
        assertEquals(listOf(null, "unlisted"), agents.choices)
        assertEquals(StartableAgent("unlisted", null, null), agents.more.single())
    }

    @Test fun libraryShowsStartableEntriesFirstAndEveryEntryOnce() {
        val library = listOf("a", "b", "c", "d").map { def(it, "worker") }
        assertEquals(listOf("d", "b", "a", "c"), libraryStartableFirst(library, listOf("d", "x", "b")).map { it.name })
        assertEquals(library, libraryStartableFirst(library, emptyList()))
    }

    @Test fun unknownUnsupportedAndEmptyStayDistinct() {
        assertEquals(AgentChoiceStatus.Loading, agentChoiceStatus(null, null, "chat"))
        assertEquals(AgentChoiceStatus.Failed("offline"), agentChoiceStatus(null, "offline", "chat"))
        assertEquals(AgentChoiceStatus.Unsupported, agentChoiceStatus(AgentOffer(false, null), null, "chat"))
        assertEquals(AgentChoiceStatus.Empty, agentChoiceStatus(offer(emptyList()), null, "chat"))
    }

    @Test fun theChoiceOfAnotherChatIsIgnored() {
        val known = offer(listOf("lead", "coder"), "other" to "coder", "chat" to "lead")
        fun selected(sessionId: String?) =
            (agentChoiceStatus(known, "later error", sessionId) as AgentChoiceStatus.Ready).selected
        assertEquals("lead", selected("chat"))
        assertNull(selected("third"))
        assertNull(selected(null))
    }

    @Test fun onlyAConfirmedChoiceCountsAsChosen() {
        for (effect in listOf(ManageEffect.APPLIED, ManageEffect.STAGED)) {
            assertEquals(AgentSelectStage.Chosen, agentSelectStage(result(true, effect)))
        }
        assertEquals(AgentSelectStage.Refused, agentSelectStage(result(false, ManageEffect.REFUSED)))
        assertEquals(AgentSelectStage.Refused, agentSelectStage(result(true, ManageEffect.REFUSED)))
        assertEquals(
            AgentSelectStage.OnDevice, agentSelectStage(result(false, ManageEffect.REFUSED, OnDeviceModelReason)),
        )
        assertEquals(AgentSelectStage.Unconfirmed, agentSelectStage(result(false, ManageEffect.UNKNOWN)))
        assertEquals(AgentSelectStage.Unconfirmed, agentSelectStage(result(true, ManageEffect.NEXT_SESSION)))
    }

    @Test fun onlyDeniedAndBusyProveARefusalBareOrWrapped() {
        for (error in listOf(MobileException.Denied("no"), MobileException.Busy("later"))) {
            assertTrue(refusedByHost(error))
            assertTrue(refusedByHost(IllegalStateException("shown", error)))
        }
        for (error in listOf(MobileException.Disconnected(), MobileException.Transport("deadline"))) {
            assertFalse(refusedByHost(error))
            assertFalse(refusedByHost(IllegalStateException("shown", error)))
        }
        assertFalse(refusedByHost(IllegalStateException("shown")))
    }

    @Test fun aFailedCreationNeverSelectsAnAgent() {
        fun start(error: Exception): StartAgentOutcome {
            var creates = 0
            val outcome = startAgentChat(
                create = { creates++; throw error },
                select = { throw AssertionError("no chat to choose an agent for") },
            )
            assertEquals(1, creates)
            return outcome
        }
        assertEquals(StartAgentOutcome.NotCreated("no"), start(MobileException.Denied("no")))
        assertEquals(StartAgentOutcome.CreateUnknown, start(MobileException.Transport("deadline")))
        assertEquals(StartAgentOutcome.CreateUnknown, start(MobileException.Disconnected()))
    }

    @Test fun aFailedChoiceKeepsTheOneCreatedChat() {
        fun start(select: () -> ManageRunResult): StartAgentOutcome {
            var creates = 0
            var selects = 0
            val outcome = startAgentChat(
                create = { creates++; "chat" },
                select = { id ->
                    selects++
                    assertEquals("chat", id)
                    select()
                },
            )
            assertEquals(1, creates)
            assertEquals(1, selects)
            return outcome
        }
        assertEquals(StartAgentOutcome.Started("chat"), start { result(true, ManageEffect.STAGED) })
        assertEquals(
            StartAgentOutcome.RunsStandard("chat", false, "host"), start { result(false, ManageEffect.REFUSED) },
        )
        assertEquals(
            StartAgentOutcome.RunsStandard("chat", true, null),
            start { result(false, ManageEffect.REFUSED, OnDeviceModelReason) },
        )
        assertEquals(
            StartAgentOutcome.RunsStandard("chat", false, "no"), start { throw MobileException.Denied("no") },
        )
        assertEquals(StartAgentOutcome.AgentUnknown("chat"), start { result(false, ManageEffect.UNKNOWN) })
        assertEquals(StartAgentOutcome.AgentUnknown("chat"), start { throw MobileException.Disconnected() })
    }

    @Test fun everyHandOverStageHasItsOwnText() {
        assertEquals(HandOffStage.entries.size, HandOffStage.entries.map(::handOffText).toSet().size)
    }

    @Test fun withoutAReceiptOnlyAnUnstartedJobCountsAsNotSent() {
        assertEquals(HandOffStage.UNCERTAIN, handOffStage(null, true))
        assertEquals(HandOffStage.NOT_STARTED, handOffStage(null, false))
        for (stage in HandOffStage.entries) {
            assertEquals(stage, handOffStage(HandOffReceipt("chat", stage, null), true))
        }
    }

    @Test fun aJobThatMayHaveReachedTheServerIsNotSentAgainDirectly() {
        assertTrue(handOffMaySendDirectly(null))
        assertTrue(handOffMaySendDirectly(HandOffStage.NOT_STARTED))
        for (stage in listOf(HandOffStage.UNCERTAIN, HandOffStage.CREATED_NOT_SUBMITTED, HandOffStage.SUBMITTED)) {
            assertFalse(stage.name, handOffMaySendDirectly(stage))
        }
    }

    @Test fun aResultOfAnotherVisitChangesNothing() {
        val visit = requireNotNull(state.overviewVisit())
        val choice = AgentChoiceState(visit)
        val known = offer(listOf("lead"))
        for (now in listOf(
            state.copy(generation = 8L).overviewVisit(), state.copy(overviewLink = "two").overviewVisit(), null,
        )) {
            assertNotEquals(visit, now)
            choice.loaded(now, Result.success(known), "fallback")
            choice.loaded(now, Result.failure(IllegalStateException("late")), "fallback")
            assertNull(choice.offer)
            assertNull(choice.loadError)
        }
        val offline = AgentChoiceState(null)
        offline.loaded(null, Result.success(known), "fallback")
        assertNull(offline.offer)

        choice.loaded(visit, Result.success(known), "fallback")
        choice.loaded(visit, Result.failure(IllegalStateException(" ")), "fallback")
        assertEquals(known, choice.offer)
        assertEquals("fallback", choice.loadError)
    }

    @Test fun handOverNamesWhyTheServerCannotTakeAJob() {
        assertEquals(R.string.overview_offline_no_profile, handOffBlock(null))
        assertEquals(R.string.overview_offline_no_profile, handOffBlock(state.copy(profile = null)))
        assertEquals(
            R.string.overview_offline_gateway, handOffBlock(state.copy(phase = ConnectionPhase.DISCONNECTED)),
        )
        assertEquals(R.string.agent_start_no_right, handOffBlock(state.copy(canCreate = false)))
        assertNull(handOffBlock(state))
    }

    @Test fun titleIsTheFirstVisibleLineWithinTheLimit() {
        assertEquals("Check the logs", handOffTitle("\n \u0007\n  Check\u0000 the logs \nand report"))
        assertEquals("a".repeat(60), handOffTitle("a".repeat(61)))
        val emoji = "\uD83D\uDE80"
        assertEquals("a".repeat(59) + emoji, handOffTitle("a".repeat(59) + emoji + emoji))
        assertNull(handOffTitle(" \n\t\n"))
    }

    @Test fun projectAndAgentAreNotCarriedOverToAnotherConnection() {
        val visit = requireNotNull(state.overviewVisit())
        val next = requireNotNull(state.copy(generation = 8L).overviewVisit())
        val handOff = HandOffState()
        handOff.text = "job"
        handOff.chooseProject(visit, "project")
        handOff.chooseAgent(visit, "lead")
        handOff.follow(null)
        handOff.follow(visit)
        assertEquals("project", handOff.projectKey)
        assertEquals("lead", handOff.agent)
        assertFalse(handOff.choiceReset)

        handOff.follow(next)
        assertNull(handOff.projectKey)
        assertNull(handOff.agent)
        assertTrue(handOff.choiceReset)
        assertEquals("job", handOff.text)
    }

    @Test fun anUnsentTextSurvivesARebuiltScreen() {
        val key = "agent-start-test"
        val handOff = HandOffDesk.of(key)
        handOff.text = "job"
        HandOffDesk.release(key)
        assertSame(handOff, HandOffDesk.of(key))
        handOff.text = ""
        HandOffDesk.release(key)
        assertNotSame(handOff, HandOffDesk.of(key))
        HandOffDesk.release(key)
    }

    @Test fun aClosedWindowDoesNotTakeTheEntryFromAnotherOne() {
        val key = "agent-start-two-windows"
        val handOff = HandOffDesk.of(key)
        assertSame(handOff, HandOffDesk.of(key))
        HandOffDesk.release(key)
        handOff.text = "job"
        HandOffDesk.release(key)
        assertSame(handOff, HandOffDesk.of(key))
        handOff.text = ""
        HandOffDesk.release(key)
        assertNotSame(handOff, HandOffDesk.of(key))
        HandOffDesk.release(key)
    }
}
