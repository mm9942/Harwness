package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobilePersonalUiaNoteTargetKind as Target
import uniffi.harw_mobile_ffi.MobilePersonalUiaScheduleKind as Kind
import uniffi.harw_mobile_ffi.MobilePersonalUiaScheduleStatus as State
import uniffi.harw_mobile_ffi.MobilePersonalUiaWorkbenchCommand as Command

class PersonalUiaWorkbenchTest {
    @Test
    fun idsAndBodyLimitsMirrorTheWireWithoutSilentlyClippingUnicode() {
        assertTrue(validNoteId("a_b-9"))
        assertTrue(validNoteId("a".repeat(80)))
        for (invalid in listOf("", "é", "a".repeat(81), "_id", "-x", ".", "../other", "two words")) {
            assertFalse(validNoteId(invalid))
        }
        assertTrue(validNoteText("ä".repeat(8_192)))
        assertFalse(validNoteText("ä".repeat(8_193)))
        assertTrue(validNoteText("ok\n\tline"))
        assertFalse(validNoteText(" \t\n "))
        for (control in listOf('\u0000', '\u061c', '\u200e', '\u202e', '\u2066', '\u206f', '\ud800')) {
            assertFalse(validNoteText("x$control"))
        }
        assertTrue(validNoteText("", query = true))
        assertTrue(validNoteText("ä".repeat(128), query = true))
        assertFalse(validNoteText("ä".repeat(129), query = true))
        assertFalse(validNoteText("x\ny", query = true))
    }

    @Test
    fun browsingAndScheduledStatusNeverBecomeEdits() {
        // The new note commands only make a preview or read what can be linked.
        val notes = listOf(
            Command.Topics, Command.LinkTargets(Target.NOTE, ""), Command.TopicTargets(0u, Target.NOTE, ""),
            Command.OpenTarget(0u), Command.LinkTarget(0u, false), Command.UnlinkTarget(0u), Command.RemoveLink(0u),
            Command.RemoveRelation(0u), Command.RemoveWithdrawnNote, Command.MemorySpaces,
            Command.RememberNote(0u, "fact"), Command.MakeTask(null),
        )
        for (read in notes + listOf(Command.Notes("", true), Command.Open(1u), Command.Scheduled, Command.Next, Command.Runs("a"))) {
            assertFalse(read.writesNote())
        }
        for (write in listOf(Command.Create("a", "new"), Command.Save("new"), Command.Delete, Command.SaveRun(0u))) {
            assertTrue(write.writesNote())
        }
        assertEquals(Kind.entries.size, Kind.entries.map { it.scheduleLabel() }.distinct().size)
        assertEquals(State.entries.size, State.entries.map { it.scheduleLabel() }.distinct().size)
    }
}
