package dev.harw.mobile

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class TerminalInteractionTest {
    @Test
    fun modifiersPreserveTerminalKeyDistinctions() {
        fun expect(expected: String, key: TerminalKey, application: Boolean = false, keys: TerminalModifiers = TerminalModifiers()) =
            assertArrayEquals(expected.toByteArray(), terminalSpecialKey(key, application, keys))
        expect("\u001b[3~", TerminalKey.Delete)
        expect("\u007f", TerminalKey.Backspace)
        expect("\u001bOA", TerminalKey.Up, application = true)
        expect("\u001b[1;5D", TerminalKey.Left, keys = TerminalModifiers(ctrl = true))
        expect("\u001b[Z", TerminalKey.Tab, keys = TerminalModifiers(shift = true))
        assertArrayEquals(byteArrayOf(3), terminalTypedText("c", TerminalModifiers(ctrl = true)))
        assertArrayEquals("猫🙂".toByteArray(), terminalTypedText("猫🙂", TerminalModifiers()))
    }

    @Test
    fun switchingWriterRequiresDisplayProofAgain() {
        val gate = RemoteTerminalInputGate<Any>()
        val first = gate.focus(Any(), 1uL, 10uL)
        assertFalse(gate.permits(first))
        assertTrue(gate.displayed(first))
        assertTrue(gate.permits(first))
        val second = gate.focus(Any(), 2uL, 11uL)
        assertFalse(gate.permits(first))
        assertFalse(gate.displayed(first))
        assertFalse(gate.permits(second))
        assertTrue(gate.displayed(second))
        assertTrue(gate.permits(second))
    }
}
