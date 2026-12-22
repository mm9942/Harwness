package dev.harw.mobile

import org.junit.Assert.*
import org.junit.Test

class CloudFileNavigationTest {
    private val source = CloudFileSource("node-a", "Laptop", false)
    private fun export(path: String?, id: String = "share") = CloudFileExport(id, "Share", path)
    private fun folder(path: String?, vararg names: String): CloudFolder = names.fold(CloudFolder(source, export(path))) { at, name ->
        requireNotNull(at.child(CloudFileEntry("opaque-$name", name, true, null, "")))
    }

    @Test fun terminalFolderJoinsTheExportPathAndTheExactNames() {
        assertEquals("/srv/books", cloudTerminalFolder(folder("/srv/books")))
        assertEquals("/srv/books", cloudTerminalFolder(folder("/srv/books/")))
        assertEquals("/", cloudTerminalFolder(folder("/")))
        assertEquals("/etc", cloudTerminalFolder(folder("/", "etc")))
        assertEquals("/srv/my books/ new ", cloudTerminalFolder(folder("/srv", "my books", " new ")))
    }

    @Test fun terminalFolderNeedsAUsableFullPath() {
        assertNull(cloudTerminalFolder(folder(null)))
        assertNull(cloudTerminalFolder(folder("books")))
        assertNull(cloudTerminalFolder(folder("/srv", "..")))
        assertNull(cloudTerminalFolder(folder("/srv", "a/b")))
        assertNull(cloudTerminalFolder(folder("/" + "a".repeat(4096))))
    }

    @Test fun theLongestExportCoversByWholeParts() {
        val root = export("/", "root")
        val outer = export("/a", "outer")
        val inner = export("/a/b/", "inner")
        val all = listOf(inner, root, outer, export(null, "unknown"))
        assertEquals(inner to listOf("c", "d e"), cloudCoveringExport(all, "/a/b/c/d e"))
        assertEquals(inner to emptyList<String>(), cloudCoveringExport(all, "/a/b"))
        assertEquals(outer to listOf("bc"), cloudCoveringExport(all, "/a/bc"))
        assertEquals(root to listOf("x"), cloudCoveringExport(all, "/x"))
        assertEquals(root to emptyList<String>(), cloudCoveringExport(all, "/"))
    }

    @Test fun nothingCoversAnUnusableFolderOrAForgottenHost() {
        val exports = listOf(export("/a"))
        assertNull(cloudCoveringExport(exports, "/b"))
        assertNull(cloudCoveringExport(exports, "a"))
        assertNull(cloudCoveringExport(exports, "/a/../b"))
        assertNull(cloudCoveringExport(exports, "/a/./b"))
        // A host that was forgotten, or is unknown, has no exports.
        assertNull(cloudCoveringExport(emptyList(), "/a"))
    }

    @Test fun backFromATerminalThatFilesOpenedLeavesIt() {
        val files = CloudTerminalStack().openFiles()
        // Files was not above a terminal before, so Back only leaves the terminal.
        assertNull(CloudTerminalStack().openTerminal().terminalBack())
        assertTrue(files.filesAbove)
        assertFalse(files.openTerminal().filesAbove)
    }

    @Test fun backFromTheTerminalReturnsToFilesOnce() {
        val terminal = CloudTerminalStack().openFiles().openTerminal()
        val files = requireNotNull(terminal.terminalBack())
        assertEquals(CloudTerminalStack(filesAbove = true), files)
        // Back from those Files shows the terminal again, and the next Back leaves it.
        assertNull(CloudTerminalStack().terminalBack())
    }
}
