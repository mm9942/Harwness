package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileContribution
import uniffi.harw_mobile_ffi.MobileContributionKind as Kind
import uniffi.harw_mobile_ffi.MobileContributionState
import uniffi.harw_mobile_ffi.MobileTeam
import uniffi.harw_mobile_ffi.MobileTeamContent
import uniffi.harw_mobile_ffi.MobileTeamGoal
import uniffi.harw_mobile_ffi.MobileTeamMember
import uniffi.harw_mobile_ffi.MobileTeamRole
import uniffi.harw_mobile_ffi.MobileTeamsCommand
import uniffi.harw_mobile_ffi.MobileWishState
import uniffi.harw_mobile_ffi.MobileWorkGrantDraft

class PersonalUiaTeamGrantsTest {
    private val plan = MobileTeamGoal.Plan(project = "trip", plan = "main", revision = 2uL)

    private fun team(goal: MobileTeamGoal = plan) = MobileTeam(
        id = "travel", revision = 5uL, archived = false,
        content = MobileTeamContent(
            name = "Travel",
            members = listOf("one", "two", "three").map { MobileTeamMember(it, MobileTeamRole.CONTRIBUTOR) },
            coordinator = "one", goal = goal,
            maxTokens = 1_000uL, wallSecs = 600u, deadline = "2026-12-31T10:00:00Z",
        ),
        usedTokens = null, usedWallSecs = null, editable = true, plannable = false, askable = true,
    )

    private fun result(author: String, team: String? = "travel", finished: Boolean = true) = MobileContribution(
        team = team, issuer = "one", recipient = author, kind = Kind.ANALYSIS, step = null,
        state = MobileContributionState.COMPLETED, blocked = null, stale = null, updatedAt = null,
        cancellable = false, finished = finished,
    )

    private val draft = MobileWorkGrantDraft(
        recipient = "two", kind = Kind.ANALYSIS, brief = "Compare the routes", maxTokens = 400uL, wallSecs = 600u,
    )

    private fun valid(
        draft: MobileWorkGrantDraft, row: MobileTeam = team(), results: Map<UInt, MobileContribution> = emptyMap(),
    ) = teamGrantValid(draft, row, "one", results)

    @Test
    fun aGrantStaysWithinItsBounds() {
        assertTrue(valid(draft))
        for (person in listOf("", "one", "four")) assertFalse(valid(draft.copy(recipient = person)))
        assertFalse(valid(draft.copy(kind = Kind.VERIFY_ARTIFACT)))
        assertTrue(valid(draft.copy(brief = "a".repeat(4_096))))
        for (brief in listOf("", " ", "a".repeat(4_097))) assertFalse(valid(draft.copy(brief = brief)))
        assertTrue(valid(draft.copy(maxTokens = 1_000_000uL, wallSecs = 3_600u)))
        for (tokens in listOf(0uL, 1_000_001uL)) assertFalse(valid(draft.copy(maxTokens = tokens)))
        for (seconds in listOf(0u, 3_601u)) assertFalse(valid(draft.copy(wallSecs = seconds)))
        assertTrue(valid(draft.copy(lifetimeSecs = 60u)))
        assertFalse(valid(draft.copy(lifetimeSecs = 0u)))
    }

    @Test
    fun onlyATeamWithAPlanHasSteps() {
        assertTrue(valid(draft.copy(step = "routes")))
        assertFalse(valid(draft.copy(step = "not a step")))
        val text = team(MobileTeamGoal.Text("Plan the trip"))
        assertTrue(valid(draft, text))
        assertFalse(valid(draft.copy(step = "routes"), text))
    }

    @Test
    fun onlyFinishedResultsOfTheTeamAreShared() {
        val rows = mapOf(
            0u to result("two"), 1u to result("three"), 2u to result("three", team = "other"),
            3u to result("three", finished = false),
        )
        assertTrue(valid(draft.copy(results = listOf(0u, 1u)), results = rows))
        for (chosen in listOf(listOf(1u, 1u), listOf(2u), listOf(3u), listOf(9u))) {
            assertFalse(valid(draft.copy(results = chosen), results = rows))
        }
        // Nobody reviews its own result.
        assertTrue(valid(draft.copy(kind = Kind.REVIEW, results = listOf(1u)), results = rows))
        assertFalse(valid(draft.copy(kind = Kind.REVIEW, results = listOf(0u)), results = rows))
        val many = (0u..7u).associateWith { result("three") }
        assertTrue(valid(draft.copy(results = (0u..6u).toList()), results = many))
        assertFalse(valid(draft.copy(results = (0u..7u).toList()), results = many))
    }

    @Test
    fun theEntriesNameExactlyWhatIsStillOffered() {
        val form = GrantEntries(null, team(), "one", mapOf(0u to result("two"), 4u to result("three")))
        assertNull(form.command())
        form.recipient = "two"
        form.brief = " Compare the routes "
        form.tokens = "400"
        form.seconds = "600"
        form.turn(4u)
        form.turn(0u)
        assertEquals(listOf(0u, 4u), form.picked())
        form.kind = Kind.REVIEW
        assertEquals(listOf(4u), form.picked())
        form.lifetime = null
        val expected = draft.copy(kind = Kind.REVIEW, results = listOf(4u))
        assertEquals(MobileTeamsCommand.PreviewGrant(null, expected), form.command())
    }

    @Test
    fun everyStateOfAProposalHasItsOwnText() {
        val states = MobileWishState.entries
        assertEquals(states.size, states.map(::teamWishStateLabel).toSet().size)
    }
}
