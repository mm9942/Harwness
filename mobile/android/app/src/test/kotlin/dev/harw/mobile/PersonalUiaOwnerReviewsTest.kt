package dev.harw.mobile

import java.time.Instant
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileAutomationStep
import uniffi.harw_mobile_ffi.MobileGoalInput
import uniffi.harw_mobile_ffi.MobileLearningScope
import uniffi.harw_mobile_ffi.MobileLearningValue
import uniffi.harw_mobile_ffi.MobileMemoryRight
import uniffi.harw_mobile_ffi.MobileMemorySource
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerCommand as Command
import uniffi.harw_mobile_ffi.MobileSharedMemoryPurpose
import uniffi.harw_mobile_ffi.MobileSharedMemoryRight

class PersonalUiaOwnerReviewsTest {
    @Test
    fun changesAlwaysRequireConfirmationEvenWhenRemovingAPermission() {
        val goal = MobileGoalInput("Goal", null, null, emptyList(), emptyList())
        val reads = listOf(
            Command.Suggest("selector"), Command.Learning, Command.Planning, Command.Memory, Command.Scheduling, Command.Outreach,
            Command.Get(0u), Command.Search(""), Command.Next, Command.PreviewTask(0u, null),
            Command.PreviewGoal("Another version"), Command.PreviewWatch, Command.PreviewStop,
            Command.PreviewWithdraw(0u), Command.PreviewQuiet(0u, 1320u, 480u), Command.PreviewPause(1u),
            Command.ReminderNotes(""), Command.PreviewReminder(0u, "id", "future", "UTC", "later"),
            Command.PreviewSchedulePause(0u), Command.PreviewScheduleCancel(0u), Command.PreviewSnooze(0u, "later"),
            Command.SharedMemory, Command.OpenShared(0u),
            Command.PreviewSharedGrant(0u, 0u, MobileSharedMemoryRight.READ, MobileSharedMemoryPurpose.CONVERSATION, null),
            Command.Automation(MobileAutomationStep.Open), Command.Automation(MobileAutomationStep.Notes("", null)),
            Command.Automation(MobileAutomationStep.UseNote(0u)), Command.Automation(MobileAutomationStep.Resume(0u, null)),
            Command.Automation(MobileAutomationStep.RunNow(0u)),
            Command.GoalDraft, Command.PreviewGoalActivate, Command.PreviewGoalEdit(goal), Command.PreviewGoalCreate(goal),
        )
        reads.forEach { assertFalse(it.writesOwnerState()) }
        val writes = listOf(
            Command.SaveSuggestion, Command.Decide(0u, false), Command.Decide(1u, true), Command.ConfirmPlan, Command.ConfirmSchedule,
            Command.ConfirmOutreach, Command.Create(0u, "name", "body"), Command.Update(0u, "text"),
            Command.Forget(0u), Command.Revoke(0u, MobileMemoryRight.OUTREACH),
            Command.Select(emptyList(), null),
            Command.CreateShared("house"), Command.ConfirmSharedGrant, Command.WithdrawShared(0u),
            Command.Automation(MobileAutomationStep.Confirm),
        )
        writes.forEach { assertTrue(it.writesOwnerState()) }
    }

    @Test
    fun closedLearningAndPlanningLabelsDoNotEchoInput() {
        assertEquals(MobileLearningScope.entries.size, MobileLearningScope.entries.map(::scopeLabel).distinct().size)
        assertEquals(MobileLearningValue.entries.size, MobileLearningValue.entries.map(::learningLabel).distinct().size)
        assertEquals(R.string.uia_management_unavailable, planningStatus("not a protocol status"))
        assertTrue(validOwnerText("ä".repeat(256), 512, false))
        assertFalse(validOwnerText("ä".repeat(257), 512, false))
        assertFalse(validOwnerText("a\nb", 512, false))
        assertFalse(validOwnerText("a\u202eb", 3072, true))
        assertTrue(validOwnerText("x".repeat(3072), 3072, true))
        assertFalse(validOwnerText("x".repeat(3073), 3072, true))
        assertTrue(validMemoryId("7-c"))
        for (invalid in listOf("../x", "", "two words", "A", "-a", "a".repeat(61))) assertFalse(validMemoryId(invalid))
    }

    @Test
    fun readProfilePreservesPriorityAndCannotAccumulateDuplicatesOrNineSources() {
        fun source(id: String, order: UInt?) = MobileMemorySource(id, false, false, true, true, order, false)
        val rows = listOf(source("a", 1u), source("b", null), source("c", 0u))
        assertEquals(listOf(2u, 0u), rows.selectedReads())
        assertEquals(listOf(0u, 2u), rows.selectedReads().toggleRead(2u).toggleRead(2u))
        val full = (0u..7u).toList()
        assertEquals(full, full.toggleRead(8u))
        assertEquals(7, full.toggleRead(3u).size)
    }

    @Test
    fun aQuietWindowSpanningMidnightCanOnlyGrow() {
        assertEquals(1320, parseQuietMinute("22:00"))
        assertEquals("00:01", quietMinuteLabel(1))
        listOf("", "24:00", "12:60", "4:00", "１２:００").forEach { assertNull(parseQuietMinute(it)) }
        assertTrue(extendsQuietWindow(1320, 360, 1260, 420))
        assertFalse(extendsQuietWindow(1320, 360, 1380, 540))
        assertFalse(extendsQuietWindow(1320, 360, 1320, 360))
        assertFalse(extendsQuietWindow(1320, 360, 0, 0))
        assertFalse(extendsQuietWindow(1320, 360, null, 420))
        val checked = "2026-03-01T10:00:00Z"
        val current = "2026-03-01T12:00:00Z"
        assertFalse(validOwnerPause(2, checked, current))
        assertFalse(validOwnerPause(25, checked, null))
        assertTrue(validOwnerPause(24, checked, current))
    }

    @Test
    fun reminderRejectsLocalGapsAndFoldsAndCannotOutliveTheGrant() {
        val zone = "Europe/Berlin"
        assertNull(ownerInstant("2026-03-29 02:30", zone))
        assertNull(ownerInstant("2026-10-25 02:30", zone))
        assertNull(ownerInstant("2026-02-29 10:30", "UTC"))
        assertNull(ownerInstant("2026-03-01 10:30", "../Zone"))
        val checked = "2026-03-01T10:00:00Z"
        val until = "2026-03-01T12:00:00Z"
        val due = ownerInstant("2026-03-01 11:30", zone)
        assertEquals(Instant.parse("2026-03-01T10:30:00Z"), due)
        assertTrue(validReminderTimes(due, Instant.parse(until), checked, until))
        assertFalse(validReminderTimes(due, due, checked, until))
        assertFalse(validReminderTimes(due, Instant.parse(until).plusSeconds(1), checked, until))
        assertFalse(validSnooze(due, "2026-03-01T10:30:00Z", checked, until))
        assertTrue(validSnooze(due, "2026-03-01T10:20:00Z", checked, until))
    }
}
