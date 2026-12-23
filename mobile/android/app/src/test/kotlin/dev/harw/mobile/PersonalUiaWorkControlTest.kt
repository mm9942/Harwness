package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import uniffi.harw_mobile_ffi.MobilePersonalUiaMessage
import uniffi.harw_mobile_ffi.MobilePersonalUiaMessageRole
import uniffi.harw_mobile_ffi.MobileWorkControlOperation

class PersonalUiaWorkControlTest {
    private val recorded = "2026-03-20T14:12:34.123456789Z"
    private val project = "project-" + "a1".repeat(32)
    private val complete = MobilePersonalUiaMessage(MobilePersonalUiaMessageRole.USER, "Compare", false, null)
        .copy(recordedAt = recorded, noteSelector = "local")

    private fun selector(message: MobilePersonalUiaMessage, thread: String?) =
        workStartSelector(PersonalUiaHistoryRow(message, false), thread)

    @Test
    fun aStartNamesItsMessageAsItsConversationDoes() {
        assertEquals("local", selector(complete, null))
        assertEquals(recorded, selector(complete, "thread-1"))
        // A message of a named conversation has no selector.
        assertEquals(recorded, selector(complete.copy(noteSelector = null), "thread-1"))
        assertNull(selector(complete.copy(noteSelector = null), null))
        assertNull(selector(complete, project))
    }

    @Test
    fun anIncompleteOrUnnamedMessageStartsNothing() {
        assertNull(selector(complete.copy(recordedAt = null), "thread-1"))
        assertNull(selector(complete.copy(truncated = true), "thread-1"))
        assertNull(selector(complete.copy(truncated = true, continuation = "next"), "thread-1"))
        assertNull(selector(complete.copy(text = "  "), "thread-1"))
        val partial = PersonalUiaHistoryRow(complete.copy(truncated = true, continuation = "next"), false)
        partial.finish(complete)
        assertNull(workStartSelector(partial, "thread-1"))
    }

    @Test
    fun onlyARefusedStartFromANamedConversationHasItsOwnSentence() {
        for (operation in MobileWorkControlOperation.entries) {
            assertEquals(R.string.uia_work_control_protected, workRefusal(operation, null))
            assertEquals(
                if (operation == MobileWorkControlOperation.START) R.string.uia_work_control_named_refused
                else R.string.uia_work_control_protected,
                workRefusal(operation, "thread-1"),
            )
        }
    }
}
