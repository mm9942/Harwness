package dev.harw.mobile

import org.junit.Assert.*
import org.junit.Test

class CloudFileCatalogTest {
    private val a = CloudFileSource("node-a", "Laptop", false)
    private val b = CloudFileSource("node-b", "Laptop", true)
    private val books = listOf(CloudFileExport("share", "Books"))

    @Test fun sameNamedSharesRemainBoundToDifferentSources() {
        val rows = visibleCloudSources(listOf(CloudCatalogRow(a, books), CloudCatalogRow(b, books)), emptySet())
        assertEquals(listOf("node-a", "node-b"), rows.map { it.source.id })
        assertEquals(listOf("Books", "Books"), rows.flatMap { it.exports }.map { it.label })
    }

    @Test fun breadcrumbsNeverResolveRemoteLabelsOrEscapeTheExport() {
        val root = CloudFolder(a, books.single())
        val entry = CloudFileEntry("opaque-child", "../secrets", true, null, "")
        val child = requireNotNull(root.child(entry))
        assertEquals("opaque-child", child.crumbs.last().id)
        assertEquals(".._secrets", child.crumbs.last().label)
        assertEquals(root, child.ancestor(0))
        assertNull(root.ancestor(-1))
        assertNull(root.child(entry.copy(isDirectory = false)))
        assertNotEquals(child, requireNotNull(CloudFolder(b, books.single()).child(entry)))
    }

    @Test fun rotatedPickerAcceptsOnlyItsOriginalFolderEntryRevisionAndLiveOwner() {
        val folder = CloudFolder(a, books.single())
        val entry = CloudFileEntry("opaque", "Book.epub", false, 12, "revision")
        val page = CloudFilePage(listOf(entry), null)
        val request = CloudFileSave<String>(folder, entry)
        val returned = requireNotNull(request.receive("destination", true, folder, page))
        assertEquals("destination", returned.destination)
        assertTrue(returned.valid(true, folder, page))
        assertNull(returned.receive("second", true, folder, page))
        assertNull(request.receive("destination", false, folder, page))
        assertNull(request.receive("destination", true, CloudFolder(b, books.single()), page))
        assertNull(request.receive("destination", true, folder, CloudFilePage(listOf(entry.copy(revision = "later")), null)))
        assertNull(request.receive(null, true, folder, page))
    }

    @Test fun previouslyAuthorizedOfflineLabelsAreScopedToOneVisit() {
        val rows = listOf(CloudCatalogRow(a, emptyList(), CloudFileIssue.Offline), CloudCatalogRow(b, emptyList(), CloudFileIssue.Offline))
        assertEquals(listOf(a), visibleCloudSources(rows, setOf(a.id)).map { it.source })
        assertTrue(visibleCloudSources(rows, emptySet()).isEmpty())
        for (reason in listOf(null, CloudFileIssue.Revoked, CloudFileIssue.IdentityChanged, CloudFileIssue.NotShared,
                CloudFileIssue.Unsupported, CloudFileIssue.OnionRequired)) {
            assertTrue(visibleCloudSources(listOf(CloudCatalogRow(a, emptyList(), reason)), setOf(a.id)).isEmpty())
        }
    }
}
