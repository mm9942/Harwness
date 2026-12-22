package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotEquals
import org.junit.Test

class DeviceApprovalTest {

    @Test
    fun argumentBoundariesStayVisible() {
        assertEquals(listOf("\"rm\"", "\"a b\""), deviceApprovalLines(listOf("rm", "a b")))
        assertEquals(listOf("\"rm\"", "\"a\"", "\"b\""), deviceApprovalLines(listOf("rm", "a", "b")))
        assertNotEquals(deviceApprovalLines(listOf("rm", "a b")), deviceApprovalLines(listOf("rm", "a", "b")))

        // An empty argument is still one line.
        assertEquals(listOf("\"printf\"", "\"\""), deviceApprovalLines(listOf("printf", "")))
    }

    @Test
    fun controlBidiAndQuoteCharactersAreEscaped() {
        assertEquals(
            listOf("\"a\\u{a}b\"", "\"a\\u{202e}b\"", "\"a\\\"b\""),
            deviceApprovalLines(listOf("a\nb", "a\u202eb", "a\"b")),
        )
    }

    @Test
    fun longCommandsAreNeverShortened() {
        val long = "x".repeat(4096)
        assertEquals(listOf("\"$long\""), deviceApprovalLines(listOf(long)))

        val argv = (0 until 64).map { "argument-$it" }
        assertEquals(argv.map { "\"$it\"" }, deviceApprovalLines(argv))
    }
}
