package dev.harw.mobile

import org.junit.Assert.*
import org.junit.Test

class OperatorCommandPolicyTest {
    @Test fun `supplementary formats are explicit in arguments and removed from the review draft`() {
        val tag = String(Character.toChars(0xe0061))
        assertEquals("a\\u{e0061}b🧪", visibleOperatorCommandArgument("a${tag}b🧪"))
        val draft = operatorCommandReviewDraft("node", "ops", "a${tag}b", "", false, false)
        assertTrue(draft.contains("│ ab"))
        assertFalse(draft.contains(tag))
    }

    @Test fun `approval is single use and bound to the exact source and displayed catalog`() {
        val approvals = OperatorCommandApprovals<Any>()
        val source = Any()
        val catalog = Any()
        val approved = approvals.offer(source, catalog, "check-disk")
        assertNull(approvals.consume(approved, Any(), catalog))
        assertNull(approvals.consume(approved, source, Any()))
        assertEquals("check-disk", approvals.consume(approved, source, catalog))
        assertNull(approvals.consume(approved, source, catalog))
    }

    @Test fun `navigation or a replacement confirmation invalidates pending approval`() {
        val approvals = OperatorCommandApprovals<Any>()
        val source = Any()
        val catalog = Any()
        val previous = approvals.offer(source, catalog, "previous")
        val replacement = approvals.offer(source, catalog, "new")
        assertNull(approvals.consume(previous, source, catalog))
        approvals.clear()
        assertNull(approvals.consume(replacement, source, catalog))
    }

    @Test fun `explicit review text labels the source and bounds both literal channels`() {
        val draft = operatorCommandReviewDraft(
            "node-a", "check-disk", "x\n/run now\n" + "🧪".repeat(8000), "holder denied", false, true,
        )
        assertTrue(draft.startsWith("Untrusted operator command output\nSource: node-a\nProfile: check-disk\n"))
        assertTrue(draft.contains("│ /run now"))
        assertTrue(draft.contains("stderr (truncated)\n│ holder denied"))
        assertTrue(draft.contains("stdout (truncated)"))
        assertTrue(draft.toByteArray().size <= 8 * 1024)
        assertFalse(draft.contains('�'))
    }
}
