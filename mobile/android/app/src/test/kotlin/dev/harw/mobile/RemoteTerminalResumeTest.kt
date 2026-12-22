package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileTerminalPhase
import uniffi.harw_mobile_ffi.MobileTerminalStatus

class RemoteTerminalResumeTest {
    @Test
    fun anAbsentTerminalHasABoundedBackoff() {
        assertEquals(listOf(250L, 500L, 1_000L, 2_000L, null), (0..4).map(::terminalResumeRetryDelay))
        assertNull(terminalResumeRetryDelay(Int.MAX_VALUE))
    }

    @Test
    fun anExistingRowWithChangedAuthorityOrInputPositionCannotResume() {
        val target = RemoteTerminalVisit.ResumeTarget(
            key = RemoteTerminalVisit.WindowKey("node", "device", "terminal", 4uL),
            sourceScope = "source",
            recoveryScope = "original-enrollment",
            requestId = "open",
            account = "operator",
            profile = "shell",
            zoom = TerminalZoomResume(100, 100, null),
            ownerScope = "owner",
            ownerReset = 1L,
            confirmedInputOffset = 9uL,
        )
        val row = MobileTerminalStatus(
            requestId = "open", nodeId = "node", account = "operator", profile = "shell",
            terminalId = "terminal", writerEpoch = 4uL, phase = MobileTerminalPhase.DETACHED,
            rows = 24u, cols = 80u, inputOffset = 9uL, outputStart = 0uL, outputEnd = 0uL,
            exitCode = null, signal = null,
        )
        assertNull(target.directoryIssue(row))
        assertFalse(target.matchesDirectoryKey(row.copy(nodeId = "another-node")))
        assertTrue(target.matchesDirectoryKey(row.copy(requestId = "different-open")))
        assertEquals(RemoteTerminalVisit.ResumeIssue.Missing, target.directoryIssue(row.copy(requestId = "different-open")))
        assertEquals(RemoteTerminalVisit.ResumeIssue.WriterChanged, target.directoryIssue(row.copy(writerEpoch = 5uL)))
        assertEquals(RemoteTerminalVisit.ResumeIssue.InputRegressed, target.directoryIssue(row.copy(inputOffset = 8uL)))
        val attached = row.copy(phase = MobileTerminalPhase.ATTACHED, writerEpoch = 5uL)
        assertTrue(target.acceptsAttachment(attached, "device", "source", "original-enrollment"))
        assertFalse(target.acceptsAttachment(attached, "device", "another-source", "original-enrollment"))
        assertFalse(target.sameSource("source", "new-enrollment"))
        assertFalse(target.acceptsAttachment(attached, "device", "source", "new-enrollment"))
    }
}
