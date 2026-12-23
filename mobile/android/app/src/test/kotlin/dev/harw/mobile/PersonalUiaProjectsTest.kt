package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileAssistantProjectRow
import uniffi.harw_mobile_ffi.MobileProject
import uniffi.harw_mobile_ffi.MobileProjectCreateOutcome
import uniffi.harw_mobile_ffi.MobileProjectMemory
import uniffi.harw_mobile_ffi.MobileProjectMemoryBadge
import uniffi.harw_mobile_ffi.MobileProjectMemorySettings
import uniffi.harw_mobile_ffi.MobileProjectMemoryState as State

class PersonalUiaProjectsTest {
    private val first = "project-" + "a1".repeat(32)
    private val second = "project-" + "b2".repeat(32)
    private val off = MobileProjectMemorySettings(
        readGeneral = false, includeUnknownOrigin = false, readProjects = false, released = false,
    )

    private fun row(
        thread: String, state: State = State.ISOLATED, revision: ULong = 3uL, label: String = "Garden",
    ) = MobileAssistantProjectRow(
        projectId = "c3".repeat(16), thread = thread, label = label, revision = revision,
        state = state, settings = off.takeIf { state == State.ISOLATED },
    )

    private fun memory(state: State, settings: MobileProjectMemorySettings?) = MobileProjectMemory(
        projectKey = "garden-key", label = "Garden", projectId = "c3".repeat(16), partId = "d4".repeat(32),
        revision = 3uL, state = state, settings = settings, selected = emptyList(), unknownOriginEntries = null,
    )

    private fun listed(key: String, label: String, badge: MobileProjectMemoryBadge?) = MobileProject(
        projectKey = key, label = label, pathHint = null, sessionCount = 0u, activeCount = 0u,
        lastActivity = "2026-12-01T10:00:00Z", memory = badge,
    )

    @Test
    fun onlyTheExactFormIsAProject() {
        assertTrue(isPersonalUiaProjectThread(first))
        for (id in listOf(
            null, "", "a", "project-", "project-" + "a1".repeat(31), first + "a", "project-" + "A1".repeat(32),
            "project-" + "g1".repeat(32), "x$first", "$first\n", "a1".repeat(32),
        )) assertFalse(isPersonalUiaProjectThread(id))
    }

    @Test
    fun labelsNameTheStateAndOnlyTheReadsThatAreOn() {
        val on = off.copy(readGeneral = true, readProjects = true)
        assertEquals(listOf(R.string.uia_projects_own), personalUiaProjectLabels(State.ISOLATED, off))
        assertEquals(listOf(R.string.uia_projects_own), personalUiaProjectLabels(State.ISOLATED, null))
        assertEquals(
            listOf(
                R.string.uia_projects_own, R.string.uia_projects_reads_general, R.string.uia_projects_reads_projects,
            ),
            personalUiaProjectLabels(State.ISOLATED, on),
        )
        for ((state, label) in listOf(
            State.LOCKED to R.string.uia_projects_locked,
            State.DELETING to R.string.uia_projects_deleting,
            State.DELETED to R.string.uia_projects_deleted,
            State.UNAVAILABLE to R.string.uia_projects_unavailable,
            State.ORDINARY to R.string.uia_projects_unknown,
            State.UNKNOWN to R.string.uia_projects_unknown,
        )) assertEquals(listOf(label), personalUiaProjectLabels(state, on))
    }

    @Test
    fun onlyAVerifiedProjectTakesMessages() {
        assertTrue(personalUiaThreadWritable(null))
        assertTrue(personalUiaThreadWritable(PersonalUiaThread("trip", "Trip")))
        assertFalse(personalUiaThreadWritable(PersonalUiaThread(first, null)))
        for (state in State.entries) {
            assertEquals(
                state == State.ISOLATED, personalUiaThreadWritable(personalUiaProjectThread(row(first, state), null)),
            )
        }
    }

    @Test
    fun fromProjectToProjectTheWayBackStays() {
        val named = PersonalUiaThread("trip", "Trip")
        assertNull(personalUiaProjectBack(null))
        assertSame(named, personalUiaProjectBack(named))
        val shown = personalUiaProjectThread(row(first), personalUiaProjectBack(named))
        assertSame(named, personalUiaProjectThread(row(second), personalUiaProjectBack(shown)).back)
        assertNull(personalUiaProjectBack(personalUiaProjectThread(row(first), null)))
        assertNull(personalUiaProjectThread(row(first, label = " "), null).name)
    }

    @Test
    fun eachProjectKeepsItsOwnDraft() {
        val keys = listOf(null, "trip", first, second).map { personalUiaThreadDraft("i", it) }
        assertEquals(keys.size, keys.toSet().size)
        assertNotEquals(personalUiaThreadFollowUps("i", first), personalUiaThreadFollowUps("i", second))
    }

    @Test
    fun onlyTheNamedRevisionStartsAgain() {
        assertTrue(personalUiaProjectStarts(row(first, State.DELETED), 3uL))
        assertFalse(personalUiaProjectStarts(row(first, State.DELETED, revision = 4uL), 3uL))
        assertFalse(personalUiaProjectStarts(row(first, State.ISOLATED), 3uL))
    }

    @Test
    fun anUnclearStartStaysUntilANewListWasSeen() {
        val memory = PersonalUiaThreadMemory()
        val slot = Any()
        assertFalse(memory.startUnclear(slot))
        memory.storeUnclearStart(slot)
        assertTrue(memory.startUnclear(slot))
        assertTrue(memory.startUnclear(slot))
        assertFalse(memory.startUnclear(Any()))
        assertFalse(memory.takeInterrupted(slot))
        memory.clearUnclearStart(slot)
        assertFalse(memory.startUnclear(slot))
    }

    @Test
    fun aNewProjectIsNormalAndItsSwitchesStartOff() {
        val draft = NewProjectDraft("Garden")
        assertFalse(draft.request("r").isolated)
        val own = draft.choose(true).request("r")
        assertTrue(own.isolated)
        assertFalse(own.readGeneral || own.readProjects || own.released)
        val normal = draft.choose(true).copy(readGeneral = true, readProjects = true, released = true)
            .choose(false).request("r")
        assertFalse(normal.isolated || normal.readGeneral || normal.readProjects || normal.released)
    }

    @Test
    fun anEditNamesOnlyWhatChanged() {
        val view = memory(State.ISOLATED, off)
        val draft = projectMemoryDraft(view)
        assertNull(projectMemoryEdit(view, draft))
        val edit = projectMemoryEdit(view, draft.readGeneral(true))
        assertEquals(true, edit?.readGeneral)
        assertEquals(3uL, edit?.expectedRevision)
        assertNull(edit?.readProjects)
        assertNull(edit?.released)
        assertNull(projectMemoryEdit(memory(State.LOCKED, null), draft))
    }

    @Test
    fun aCreatedProjectKeepsItsIdAndKindOfMemory() {
        for (state in listOf(State.ISOLATED, State.ORDINARY)) {
            val answer = ProjectMemoryAnswer.Got<MobileProjectCreateOutcome>(
                MobileProjectCreateOutcome.Created(memory(state, off.takeIf { state == State.ISOLATED }), null),
            )
            val step = projectCreateStep(ProjectMemoryChange.Create(NewProjectDraft("Garden")), answer, false)
            val made = step.stage as ProjectMemoryStage.Created
            assertEquals("c3".repeat(16), made.projectId)
            assertEquals(state == State.ISOLATED, made.isolated)
        }
    }

    @Test
    fun theKeyIsSearchedByIdAndTheLabelOnlyOrders() {
        val id = "c3".repeat(16)
        val rows = listOf(
            listed("normal", "Garden", MobileProjectMemoryBadge(State.ORDINARY)),
            listed("silent", "Garden", null),
            listed("foreign", "Garden", MobileProjectMemoryBadge(State.ISOLATED, projectId = "e5".repeat(16))),
            listed("other", "House", MobileProjectMemoryBadge(State.LOCKED)),
            listed("label", "Garden", MobileProjectMemoryBadge(State.DELETED)),
            listed("exact", "House", MobileProjectMemoryBadge(State.ISOLATED, projectId = id)),
        )
        assertEquals(listOf("exact", "label", "other"), projectMemoryCandidates(rows, id, "Garden"))
    }
}
