package dev.harw.mobile

import java.io.File
import javax.xml.parsers.DocumentBuilderFactory
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test
import org.w3c.dom.Element
import uniffi.harw_mobile_ffi.MobileTerminalException
import uniffi.harw_mobile_ffi.MobileTerminalPhase
import uniffi.harw_mobile_ffi.MobileTerminalProfile
import uniffi.harw_mobile_ffi.MobileTerminalStatus
import uniffi.harw_mobile_ffi.ServerProfile

class RemoteTerminalTabsTest {
    private class Item(val name: String) {
        override fun equals(other: Any?) = other is Item && other.name == name
        override fun hashCode() = name.hashCode()
    }

    private fun status(folder: String?) = MobileTerminalStatus(
        requestId = "open", nodeId = "node", account = "operator", profile = "shell",
        terminalId = "terminal", writerEpoch = 4uL, phase = MobileTerminalPhase.ATTACHED,
        rows = 24u, cols = 80u, inputOffset = 0uL, outputStart = 0uL, outputEnd = 0uL,
        exitCode = null, signal = null, startDirectory = folder,
    )

    @Test
    fun onlyAConfirmedEndClosesTheTab() {
        assertNull(terminalEndResult(confirmed = true))
        assertEquals(TerminalEnd.Unconfirmed(), terminalEndResult(confirmed = false))
        assertEquals(TerminalEnd.Unconfirmed(), terminalEndFailure(MobileTerminalException.Unknown()))
        assertEquals(
            TerminalEnd.NotEnded(R.string.shell_grant_required),
            terminalEndFailure(MobileTerminalException.GrantRequired()),
        )
        assertEquals(
            TerminalEnd.NotEnded(R.string.shell_unavailable),
            terminalEndFailure(MobileTerminalException.Unavailable()),
        )
    }

    @Test
    fun aFailedRetryKeepsAnEarlierRequestUncertain() {
        assertEquals(
            TerminalEnd.Unconfirmed(R.string.shell_unavailable),
            terminalEndFailure(MobileTerminalException.Unavailable(), TerminalEnd.Unconfirmed()),
        )
    }

    @Test
    fun anUnknownOrDetachedSessionHasNotEnded() {
        val ended = setOf(
            MobileTerminalPhase.CLOSING, MobileTerminalPhase.EXITED,
            MobileTerminalPhase.REVOKED, MobileTerminalPhase.LOST,
        )
        for (phase in MobileTerminalPhase.entries) assertEquals(phase.name, phase in ended, terminalEnded(phase))
    }

    @Test
    fun theNeighbourOfAClosedTabBecomesActive() {
        val first = Item("first")
        val middle = Item("middle")
        val last = Item("last")
        val tabs = listOf(first, middle, last)
        assertSame(last, terminalNeighbour(tabs, middle))
        assertSame(middle, terminalNeighbour(tabs, first))
        assertSame(middle, terminalNeighbour(tabs, last))
        assertNull(terminalNeighbour(listOf(first), first))
        assertNull(terminalNeighbour(tabs, Item("other")))
        // Equal is not identical.
        assertNull(terminalNeighbour(tabs, Item("middle")))
        val twin = Item("first")
        assertSame(last, terminalNeighbour(listOf(first, twin, last), twin))
    }

    @Test
    fun aReachedLimitNamesTheRealOne() {
        val busy = MobileTerminalException.Busy()
        assertEquals(R.string.shell_limit, terminalStartIssue(busy, TerminalMaxTabs))
        assertEquals(R.string.terminal_tab_limit_host, terminalStartIssue(busy, TerminalMaxTabs - 1))
        assertEquals(
            R.string.shell_directory_unavailable,
            terminalStartIssue(MobileTerminalException.DirectoryUnavailable(), TerminalMaxTabs),
        )
    }

    @Test
    fun aDuplicateKeepsProfileAndFolderAndNeverInventsOne() {
        val known = RemoteTerminalVisit.Launch.duplicate(status("/srv/project"))
        assertEquals("/srv/project", known.directory)
        assertEquals(MobileTerminalProfile("shell", "operator"), known.wanted)
        assertNull(known.sourceId)
        assertNull(RemoteTerminalVisit.Launch.duplicate(status(null)).directory)
    }

    @Test
    fun aDuplicateNeedsTheSameProfileUnderTheSameAccount() {
        val shell = MobileTerminalProfile("shell", "operator")
        val root = MobileTerminalProfile("owner-root", "root")
        assertEquals(listOf(shell), terminalLaunchProfiles(listOf(root, shell), shell))
        assertEquals(
            emptyList<MobileTerminalProfile>(),
            terminalLaunchProfiles(listOf(root, MobileTerminalProfile("shell", "root")), shell),
        )
        assertEquals(listOf(root, shell), terminalLaunchProfiles(listOf(root, shell), wanted = null))
    }

    @Test
    fun twoQuickTapsStartOneSession() {
        val launch = RemoteTerminalVisit.Launch(null)
        assertFalse(launch.claimStart())
        launch.profile = MobileTerminalProfile("shell", "operator")
        assertTrue(launch.claimStart())
        assertTrue(launch.starting)
        assertFalse(launch.claimStart())

        val failed = RemoteTerminalVisit.Launch(null)
        failed.profile = MobileTerminalProfile("shell", "operator")
        failed.failure = R.string.shell_outcome_unknown
        assertFalse(failed.claimStart())
    }

    @Test
    fun anAutomaticLaunchStaysCompactUntilAProfileIsActuallyChosen() {
        val pin = ServerProfile(
            version = 1U, label = "host", endpoint = "", serverNodeId = "node",
            serverPublicKeyHex = "01", onion = "node.onion:443",
        )
        val launch = RemoteTerminalVisit.Launch(null)
        assertTrue(launch.selectHost(pin, fromPicker = false))
        assertFalse(launch.selectHost(pin, fromPicker = true))
        assertSame(pin, launch.pin)
        assertFalse(launch.detail)
        launch.profiles = listOf(MobileTerminalProfile("shell", "operator"), MobileTerminalProfile("owner-root", "root"))
        launch.selectProfile(MobileTerminalProfile("shell", "operator"))
        assertNull(launch.profile)
        assertFalse(launch.detail)
        launch.selectProfile(launch.profiles.last())
        assertTrue(launch.detail)
        assertSame(launch.profiles.last(), launch.profile)
    }

    @Test
    fun aLaunchAsksOnlyWhileSeveralProfilesAreOpen() {
        val launch = RemoteTerminalVisit.Launch("/srv/project", "node")
        assertFalse(launch.choosesProfile)
        launch.profiles = listOf(MobileTerminalProfile("shell", "operator"), MobileTerminalProfile("owner-root", "root"))
        assertTrue(launch.choosesProfile)
        launch.profile = launch.profiles.first()
        assertFalse(launch.choosesProfile)
    }

    @Test
    fun theTabTextsExistOnceInEveryLanguage() {
        val keys = setOf(
            "new", "opening", "choose_host", "menu", "duplicate", "folder", "folder_unknown", "limit_host",
            "host_missing", "no_profile", "ending", "end_unconfirmed", "not_ended", "retry", "close_view",
        ).map { "terminal_tab_$it" }
        val allKeys = keys + "terminal_tab_connecting" + "terminal_tab_root_target"
        val parser = DocumentBuilderFactory.newInstance().newDocumentBuilder()
        fun names(file: File): List<String> {
            val nodes = parser.parse(file).documentElement.childNodes
            return (0 until nodes.length).mapNotNull { nodes.item(it) as? Element }.map { it.getAttribute("name") }
        }
        for (folder in listOf("values", "values-de", "values-es", "values-fr")) {
            val file = File("src/main/res/$folder/terminal_tabs_strings.xml")
            assertTrue("$folder has no tab texts", file.isFile)
            assertEquals(folder, keys.sorted(), names(file).sorted())
            for (other in File("src/main/res/$folder").listFiles().orEmpty()) {
                if (other.extension != "xml" || other.name in setOf(file.name, "terminal_tabs.xml")) continue
                assertEquals("$folder/${other.name}", emptySet<String>(), names(other).toSet() intersect allKeys.toSet())
            }
        }
    }

    @Test
    fun connectingAndRootLabelsExistInEveryLocale() {
        val parser = DocumentBuilderFactory.newInstance().newDocumentBuilder()
        for (folder in listOf("values", "values-de", "values-es", "values-fr")) {
            val file = File("src/main/res/$folder/terminal_tabs.xml")
            assertTrue("$folder has no dedicated tab state strings", file.isFile)
            val nodes = parser.parse(file).documentElement.childNodes
            val values = (0 until nodes.length).mapNotNull { nodes.item(it) as? Element }
                .associate { it.getAttribute("name") to it.textContent }
            assertEquals(setOf("terminal_tab_connecting", "terminal_tab_root_target"), values.keys)
            assertTrue("$folder has no connecting label", values.getValue("terminal_tab_connecting").isNotBlank())
            assertTrue("$folder has no root target label", values.getValue("terminal_tab_root_target").contains("%1\$s"))
        }
    }

}
