package dev.harw.mobile

import org.junit.Assert.*
import org.junit.Test

class RemoteTerminalInputTest {
    @Test fun delayedImeCommitCannotEnterAnotherTabOrWriterEpoch() {
        val gate = RemoteTerminalInputGate<Any>()
        val first = Any()
        val second = Any()
        val old = gate.focus(first, 1uL, 10uL)
        assertFalse(gate.permits(old))
        assertTrue(gate.displayed(old))
        assertTrue(gate.permits(old))
        gate.clear()
        val next = gate.focus(second, 2uL, 11uL)
        assertFalse(gate.displayed(old))
        assertFalse(gate.permits(old))
        assertTrue(gate.displayed(next))
        assertTrue(gate.permits(next))
        gate.clear(next)
        assertFalse(gate.permits(next))
    }

    @Test fun keyboardModifiersAndCursorModesProduceExactTerminalBytes() {
        assertArrayEquals(byteArrayOf(3), remoteTerminalInput("c", ctrl = true))
        assertArrayEquals(byteArrayOf(27, 9), remoteTerminalInput("\t", alt = true))
        assertArrayEquals(byteArrayOf(127), remoteTerminalInput("\u007f"))
        assertEquals("\u001bOA", remoteTerminalKey(TerminalKey.Up, applicationCursor = true))
        assertEquals("\u001b[A", remoteTerminalKey(TerminalKey.Up, applicationCursor = false))
        assertNull(remoteTerminalInput("あ", ctrl = true))
        assertNull(remoteTerminalInput("x".repeat(16_385)))
    }
}
