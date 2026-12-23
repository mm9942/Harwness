package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileAskingDraft
import uniffi.harw_mobile_ffi.MobileAskingMode as Mode
import uniffi.harw_mobile_ffi.MobileAskingState as State
import uniffi.harw_mobile_ffi.MobileContributionKind as Kind
import uniffi.harw_mobile_ffi.MobileTeam
import uniffi.harw_mobile_ffi.MobileTeamContent
import uniffi.harw_mobile_ffi.MobileTeamGoal
import uniffi.harw_mobile_ffi.MobileTeamMember
import uniffi.harw_mobile_ffi.MobileTeamRole

class PersonalUiaOwnerTeamsTest {
    private fun team(vararg members: String, editable: Boolean = true, askable: Boolean = false) = MobileTeam(
        id = "travel", revision = 5uL, archived = false,
        content = MobileTeamContent(
            name = "Travel", members = members.map { MobileTeamMember(it, MobileTeamRole.CONTRIBUTOR) },
            coordinator = members.first(), goal = MobileTeamGoal.Text("Plan the trip"),
            maxTokens = 1_000uL, wallSecs = 600u, deadline = "2026-12-31T10:00:00Z",
        ),
        usedTokens = null, usedWallSecs = null, editable = editable, plannable = false, askable = askable,
    )

    private val draft = MobileAskingDraft(
        recipient = "two", kind = Kind.REVIEW, mode = Mode.STANDING, maxRequests = 3u, maxTokens = 400uL,
        lifetimeSecs = null,
    )

    private fun valid(draft: MobileAskingDraft) = teamAskValid(draft, team("one", "two", askable = true), "one")

    @Test
    fun aPermissionStaysWithinItsBounds() {
        for (requests in listOf(2u, 3u, 100u)) assertTrue(valid(draft.copy(maxRequests = requests)))
        for (requests in listOf(0u, 1u, 101u)) assertFalse(valid(draft.copy(maxRequests = requests)))
        val one = draft.copy(mode = Mode.ONE_TASK, maxRequests = 1u)
        assertTrue(valid(one))
        for (requests in listOf(0u, 2u)) assertFalse(valid(one.copy(maxRequests = requests)))
        for (tokens in listOf(1uL, 1_000_000uL)) assertTrue(valid(draft.copy(maxTokens = tokens)))
        for (tokens in listOf(0uL, 1_000_001uL)) assertFalse(valid(draft.copy(maxTokens = tokens)))
        assertTrue(valid(draft.copy(kind = Kind.ANALYSIS)))
        assertFalse(valid(draft.copy(kind = Kind.VERIFY_ARTIFACT)))
        assertTrue(valid(draft.copy(lifetimeSecs = 60u)))
        assertFalse(valid(draft.copy(lifetimeSecs = 0u)))
        val first = draft.copy(mode = Mode.ASK_FIRST)
        for (requests in listOf(2u, 100u)) assertTrue(valid(first.copy(maxRequests = requests)))
        for (requests in listOf(0u, 1u, 101u)) assertFalse(valid(first.copy(maxRequests = requests)))
    }

    @Test
    fun onlyAnotherMemberCanBeAsked() {
        for (person in listOf("", "one", "three")) assertFalse(valid(draft.copy(recipient = person)))
    }

    @Test
    fun aTeamNamesWhyNobodyCanBeAllowedToAsk() {
        assertNull(teamAskBlockedLabel(team("one", "two", askable = true), "one"))
        assertNull(teamAskBlockedLabel(team("one", "two", editable = false), "one"))
        assertEquals(R.string.uia_teams_ask_not_member, teamAskBlockedLabel(team("two", "three"), "one"))
        assertEquals(R.string.uia_teams_ask_alone, teamAskBlockedLabel(team("one"), "one"))
        assertEquals(R.string.uia_teams_ask_deadline, teamAskBlockedLabel(team("one", "two"), "one"))
    }

    @Test
    fun everyStateOfAPermissionHasItsOwnText() {
        assertEquals(State.entries.size, State.entries.map(::teamAskStateLabel).toSet().size)
    }

    @Test
    fun aDailyPermissionIsDescribedByItsOwnTexts() {
        assertEquals(R.string.uia_teams_ask_used, teamAskUsedLabel(false))
        assertEquals(R.string.uia_teams_ask_used_daily, teamAskUsedLabel(true))
        assertEquals(R.string.uia_teams_ask_uses, teamAskUsesLabel(false))
        assertEquals(R.string.uia_teams_ask_uses_daily, teamAskUsesLabel(true))
    }
}
