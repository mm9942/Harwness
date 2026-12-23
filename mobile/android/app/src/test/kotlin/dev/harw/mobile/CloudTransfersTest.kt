package dev.harw.mobile

import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import java.io.IOException
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileLocalRule
import uniffi.harw_mobile_ffi.MobileTransfer
import uniffi.harw_mobile_ffi.MobileTransferFailure
import uniffi.harw_mobile_ffi.MobileTransferKind
import uniffi.harw_mobile_ffi.MobileTransferState
import uniffi.harw_mobile_ffi.ServerProfile
import uniffi.harw_mobile_ffi.TransferFileException
import uniffi.harw_mobile_ffi.TransferSink

class CloudTransfersTest {
    private fun job(
        id: String, state: MobileTransferState, name: String? = "$id.pdf", done: ULong? = 25uL, total: ULong? = 100uL,
        speed: ULong? = 10uL, files: ULong? = 4uL, filesDone: ULong? = 1uL,
        kind: MobileTransferKind? = MobileTransferKind.DOWNLOAD,
    ) = MobileTransfer(
        id = id, kind = kind, name = name, host = "host", to = null, state = state,
        bytesDone = done, bytesTotal = total, bytesPerSecond = speed, filesTotal = files, filesDone = filesDone,
        filesSkipped = 0uL, filesFailed = 0uL, foldersFailed = 0uL,
    )

    private fun running(vararg jobs: MobileTransfer) = CloudTransferStatus(loaded = true, transfers = jobs.toList(), running = true)
    private fun ended(vararg jobs: MobileTransfer) = CloudTransferStatus(loaded = true, transfers = jobs.toList())
    private fun failed(reason: MobileTransferFailure) = MobileTransferState.Failed(reason, true)

    // ---- notification ----

    @Test
    fun oneTransferShowsItsNameButNotOnALockedScreen() {
        val notice = checkNotNull(cloudTransferNotice(running(job("a", MobileTransferState.Running))))
        assertEquals("a.pdf", notice.title.name)
        assertNull(notice.publicTitle.name)
        assertTrue(notice.details.none { it.name != null || "a.pdf" in it.arguments })
        assertEquals(25, notice.percent)
        assertEquals(
            listOf(
                CloudTransferText(R.string.cloud_transfer_files, listOf(1L, 4L)),
                CloudTransferText(R.string.cloud_transfer_speed, listOf(CloudBytes(10))),
                CloudTransferText(R.string.cloud_transfer_remaining, listOf(CloudBytes(75))),
            ),
            notice.details,
        )
        assertEquals(listOf(CloudTransferAction.Pause, CloudTransferAction.Cancel), notice.actions)
        assertEquals(listOf("a"), notice.ids)
    }

    @Test
    fun severalTransfersAreCountedAndAddedUp() {
        val notice = checkNotNull(cloudTransferNotice(running(
            job("a", MobileTransferState.Running), job("b", MobileTransferState.Queued, speed = null),
            job("c", MobileTransferState.Paused),
        )))
        assertEquals(CloudTransferText(R.plurals.cloud_transfer_active, listOf(2), quantity = 2), notice.title)
        assertEquals(CloudTransferText(R.string.cloud_transfer_files, listOf(2L, 8L)), notice.details.first())
        assertEquals(CloudTransferText(R.string.cloud_transfer_remaining, listOf(CloudBytes(150))), notice.details.last())
        assertEquals(listOf("a", "b"), notice.ids)
    }

    @Test
    fun unknownValuesAreLeftOutAndNeverZero() {
        val notice = checkNotNull(cloudTransferNotice(running(
            job("a", MobileTransferState.Running),
            job("b", MobileTransferState.Running, total = null, speed = null, files = null),
        )))
        assertTrue(notice.details.isEmpty())
        assertNull(notice.percent)
        assertNull(cloudTransferNotice(CloudTransferStatus(running = true)))
    }

    @Test
    fun lockedPausedAndRefusedTransfersSayWhatHelps() {
        val locked = job("a", MobileTransferState.WaitingUnlock, name = null, done = null, total = null)
        val unlock = checkNotNull(cloudTransferNotice(ended(locked).copy(wait = CloudTransferWait.Unlock)))
        assertEquals(listOf(CloudTransferText(R.string.cloud_transfer_wait_unlock)), unlock.details)
        assertEquals(unlock.publicTitle, unlock.title)

        val paused = ended(job("a", MobileTransferState.Paused))
        assertNull(cloudTransferNotice(paused))
        val notice = checkNotNull(cloudTransferNotice(paused, setOf("a")))
        assertEquals(listOf(CloudTransferText(R.string.cloud_transfer_paused)), notice.details)
        assertEquals(listOf(CloudTransferAction.Continue, CloudTransferAction.Cancel), notice.actions)

        val refused = ended(job("a", MobileTransferState.Queued)).copy(wait = CloudTransferWait.Background)
        val open = checkNotNull(cloudTransferNotice(refused))
        assertEquals(listOf(CloudTransferText(R.string.cloud_transfer_wait_background)), open.details)
        assertEquals(listOf(CloudTransferAction.Continue, CloudTransferAction.Cancel), open.actions)
    }

    @Test
    fun theMostImportantEndOfThisRunIsShown() {
        val done = job("done", MobileTransferState.Done)
        val gone = job("gone", failed(MobileTransferFailure.PLACE_GONE))
        val broken = job("broken", failed(MobileTransferFailure.NO_SPACE))
        val all = setOf("done", "gone", "broken")
        assertEquals(listOf("gone"), cloudTransferNotice(ended(done, gone, broken), all)?.ids)
        assertEquals(listOf("broken"), cloudTransferNotice(ended(done, gone, broken), setOf("done", "broken"))?.ids)
        val lost = checkNotNull(cloudTransferNotice(ended(done).copy(keyLost = 1, mayExist = 2), all))
        assertEquals(
            listOf(
                CloudTransferText(R.plurals.cloud_transfer_key_lost, listOf(1), quantity = 1),
                CloudTransferText(R.plurals.cloud_transfer_may_exist, listOf(2), quantity = 2),
            ),
            lost.details,
        )
        assertEquals("done.pdf", cloudTransferNotice(ended(done), all)?.title?.name)
        // It was finished before this run.
        assertNull(cloudTransferNotice(ended(done), emptySet()))
    }

    @Test
    fun theSchedulerOnlyHearsKnownSizes() {
        val download = job("a", MobileTransferState.Running)
        assertEquals(75L to 0L, cloudTransferBytes(listOf(download)))
        assertEquals(150L to 75L, cloudTransferBytes(listOf(download, job("b", MobileTransferState.Queued, kind = MobileTransferKind.COPY))))
        assertEquals(75L to null, cloudTransferBytes(listOf(download, job("c", MobileTransferState.Queued, total = null, kind = MobileTransferKind.UPLOAD))))
        assertEquals(null to null, cloudTransferBytes(listOf(download, job("d", MobileTransferState.WaitingUnlock, kind = null))))
    }

    // ---- network and start ----

    @Test
    fun onlyTheSwitchExcludesMeteredNetworks() {
        assertTrue(cloudNetworkAllowed(wifiOnly = false, connected = true, metered = true))
        assertTrue(cloudNetworkAllowed(wifiOnly = false, connected = true, metered = false))
        assertTrue(cloudNetworkAllowed(wifiOnly = true, connected = true, metered = false))
        assertFalse(cloudNetworkAllowed(wifiOnly = true, connected = true, metered = true))
        for (wifiOnly in listOf(true, false)) for (metered in listOf(true, false)) {
            assertFalse(cloudNetworkAllowed(wifiOnly, connected = false, metered = metered))
        }
    }

    @Test
    fun eachAndroidVersionStartsInItsOwnWay() {
        for (sdk in listOf(28, 30, 31, 33)) assertEquals(CloudTransferCarrier.ServiceWithJob, cloudTransferCarrier(sdk))
        assertEquals(CloudTransferCarrier.UserInitiatedJob, cloudTransferCarrier(34))
        for (sdk in listOf(28, 30)) {
            assertTrue(jobStartsService(sdk, foreground = false))
            assertTrue(jobStartsService(sdk, foreground = true))
        }
        for (sdk in listOf(31, 33)) {
            assertFalse(jobStartsService(sdk, foreground = false))
            assertTrue(jobStartsService(sdk, foreground = true))
        }
        assertFalse(jobStartsService(34, foreground = true))
    }

    // ---- hosts ----

    private fun profile(node: String, onion: String? = "$node.onion:443", key: String = "01") = ServerProfile(
        version = 1U, label = node, endpoint = "", serverNodeId = node, serverPublicKeyHex = key, onion = onion,
    )

    @Test
    fun theHostSetKeepsEveryPinAndTheActiveProfileWins() {
        val active = profile("active")
        val hosts = cloudHostSet(
            active = active,
            saved = listOf(active, profile("saved"), profile("direct", onion = null)),
            pins = linkedMapOf(
                "forgotten owner" to listOf(profile("kept"), profile("active", key = "02"), profile("shared", key = "02")),
                "owner" to listOf(profile("shared"), profile("phone")),
            ),
            activeOwner = "owner", device = "phone",
        )
        assertEquals(listOf("active", "shared", "saved", "kept"), hosts.map { it.target.serverNodeId })
        assertTrue(hosts.all { it.anchor == active && it.target.serverPublicKeyHex == "01" })
    }

    @Test
    fun withoutAnActiveOnionEachHostIsItsOwnAnchor() {
        for (active in listOf(null, profile("direct", onion = null))) {
            val hosts = cloudHostSet(active, listOfNotNull(active), mapOf("owner" to listOf(profile("a"), profile("b"))), null, "phone")
            assertEquals(listOf("a", "b"), hosts.map { it.anchor.serverNodeId })
            assertTrue(hosts.all { it.anchor == it.target })
        }
    }

    @Test
    fun aDamagedPinDocumentNeverBecomesASmallerSet() {
        val parse = { text: String -> if (text == "bad") error("damaged") else profile(text) }
        assertEquals(emptyMap<String, List<ServerProfile>>(), savedFilePins(null, parse))
        assertEquals(
            mapOf("one" to listOf(profile("a"), profile("b")), "two" to listOf(profile("c"))),
            savedFilePins("""{"one":["a","b"],"two":["c"]}""", parse),
        )
        for (damaged in listOf("", "[]", """{"one":["a"""", """{"one":"a"}""", """{"one":["a",7]}""", """{"one":["a"],"two":["bad"]}""")) {
            assertThrows(damaged, Exception::class.java) { savedFilePins(damaged, parse) }
        }
    }

    // ---- places ----

    @Test
    fun placesSurviveBeingStored() {
        for (place in listOf(
            CloudPlace.Document("content://docs/document/1", fresh = true), CloudPlace.Document("content://docs/document/1"),
            CloudPlace.InTree("content://docs/tree/1", listOf("Fotos \"2026\"", "ü.jpg")), CloudPlace.View("id"),
        )) assertEquals(place, CloudPlace.parse(place.encode()))
        for (invalid in listOf(
            "", "null", "[]", "{}", """{"document":"a"}""", """{"document":"","fresh":true}""", """{"document":"a","fresh":"true"}""",
            """{"tree":"a","path":[]}""", """{"tree":"a","path":[".."]}""", """{"tree":"a","path":["."]}""",
            """{"tree":"a","path":["b/c"]}""", """{"tree":"a","path":["b",""]}""", """{"tree":"a","path":["b",1]}""",
            """{"view":"a","more":1}""", """{"other":"a"}""",
        )) assertThrows(invalid, TransferFileException.Failed::class.java) { CloudPlace.parse(invalid) }
    }

    @Test
    fun localNamesFitEveryStorageAndKeepTheirExtension() {
        assertEquals("a_b_c.txt", cloudLocalName("a:b?c\u0007.txt"))
        assertEquals("file", cloudLocalName(".."))
        for (label in listOf("ü".repeat(140) + ".pdf", "a".repeat(400) + ".pdf", "\uD83D\uDE00".repeat(100) + ".pdf")) {
            val name = cloudLocalName(label)
            assertTrue(name.endsWith(".pdf"))
            assertTrue(name.encodeToByteArray().size <= 200)
            assertEquals(name, name.encodeToByteArray().decodeToString())
            assertTrue(cloudNumberedName(name, 12).let { it.endsWith(" (12).pdf") && it.encodeToByteArray().size <= 200 })
        }
    }

    @Test
    fun entriesOfOneFolderNeverShareAPlace() {
        val places = CloudTreePlaces("tree")
        val folder = places.folder(emptyList(), "Docs")
        assertEquals(listOf("docs (2)"), places.folder(emptyList(), "docs"))
        fun file(parent: List<String>, label: String) = (CloudPlace.parse(places.file(parent, label)) as CloudPlace.InTree).path
        assertEquals(listOf("Docs", "a.txt"), file(folder, "a.txt"))
        assertEquals(listOf("Docs", "A (2).txt"), file(folder, "A.txt"))
        assertEquals(listOf("Docs", "a (3).txt"), file(folder, "a.txt"))
        assertEquals(listOf("a.txt"), file(emptyList(), "a.txt"))
    }

    @Test
    fun aNewFolderKeepsTheStructureBelowTheSharedOne() {
        val places = cloudFolderPlaces("tree", listOf("top/docs/a.txt", null, "top/docs/sub/b.txt", "top/docs/sub/c.txt"))
        assertEquals(
            listOf(listOf("a.txt"), null, listOf("sub", "b.txt"), listOf("sub", "c.txt")),
            places.map { place -> place?.let { (CloudPlace.parse(it) as CloudPlace.InTree).path } },
        )
        assertEquals(CloudPlace.InTree("tree", listOf("b.txt")).encode(), cloudFolderPlaces("tree", listOf("a/b.txt")).single())
    }

    // ---- files ----

    /** Behaves like the storage of Android: a taken name gets a number, and nothing is overwritten. */
    private class FakeDocuments(private val canRename: Boolean = true) : CloudDocuments {
        class Node(var name: String, val parent: String, val directory: Boolean, var bytes: ByteArray = ByteArray(0))

        val nodes = linkedMapOf<String, Node>()
        var access = true
        var listings = 0
        var beforeRename: () -> Unit = {}
        private var next = 0

        fun put(name: String, text: String = "", parent: String = "tree", directory: Boolean = false): String {
            val uri = "doc-${next++}"
            nodes[uri] = Node(name, parent, directory, text.encodeToByteArray())
            return uri
        }

        fun text(name: String): String? = nodes.values.singleOrNull { it.name == name }?.bytes?.decodeToString()
        fun names(): List<String> = nodes.values.map { it.name }.sorted()

        private fun allowed() {
            if (!access) throw SecurityException("private text")
        }

        private fun document(uri: String): CloudDocument? = nodes[uri]?.let {
            CloudDocument(uri, it.name, it.directory, if (it.directory) null else it.bytes.size.toLong(), canRename)
        }

        private fun free(name: String, parent: String, self: String? = null): String {
            fun taken(name: String) = nodes.any { (uri, node) -> uri != self && node.parent == parent && node.name == name }
            if (!taken(name)) return name
            val dot = name.lastIndexOf('.').takeIf { it > 0 } ?: name.length
            return (1..99).map { "${name.substring(0, dot)} ($it)${name.substring(dot)}" }.first { !taken(it) }
        }

        override fun root(tree: String): CloudDocument {
            allowed()
            return CloudDocument(tree, tree, directory = true, size = null, canRename = false)
        }

        override fun find(uri: String): CloudDocument? {
            allowed()
            return document(uri)
        }

        override fun children(folder: CloudDocument): List<CloudDocument> {
            allowed()
            listings++
            return nodes.filterValues { it.parent == folder.uri }.keys.mapNotNull(::document)
        }

        override fun create(folder: CloudDocument, mime: String, name: String): CloudDocument {
            allowed()
            val uri = put(free(name, folder.uri), parent = folder.uri, directory = mime == "vnd.android.document/directory")
            return checkNotNull(document(uri))
        }

        override fun rename(document: CloudDocument, name: String): CloudDocument {
            allowed()
            check(canRename)
            beforeRename()
            val node = nodes.getValue(document.uri)
            node.name = free(name, node.parent, document.uri)
            return checkNotNull(document(document.uri))
        }

        override fun delete(document: CloudDocument) {
            allowed()
            checkNotNull(nodes.remove(document.uri))
        }

        override fun input(uri: String): CloudInput {
            allowed()
            val bytes = nodes.getValue(uri).bytes
            return CloudInput(ByteArrayInputStream(bytes), bytes.size.toLong())
        }

        override fun output(uri: String): CloudOutput {
            allowed()
            val node = nodes.getValue(uri)
            node.bytes = ByteArray(0)
            return object : CloudOutput {
                private val written = ByteArrayOutputStream()
                override fun write(bytes: ByteArray) {
                    written.write(bytes)
                    node.bytes = written.toByteArray()
                }
                override fun finish() = Unit
                override fun close() = Unit
            }
        }
    }

    private val place = CloudPlace.InTree("tree", listOf("a.txt")).encode()
    private val key = "harw-" + sha256Hex(place.encodeToByteArray()).take(16)

    private fun files(documents: CloudDocuments, removing: Boolean = false) = CloudTransferFiles(documents) { removing }

    private fun TransferSink.save(text: String) {
        restart()
        write(text.encodeToByteArray())
        finish()
    }

    private fun digest(text: String) = CloudBlake3().apply { update(text.encodeToByteArray()) }.digest()

    @Test
    fun aLostPermissionAsksForANewPlace() {
        val documents = FakeDocuments().apply { access = false }
        val files = files(documents)
        val document = CloudPlace.Document("doc-0").encode()
        for (at in listOf(place, document)) {
            assertThrows(TransferFileException.Gone::class.java) { files.check(at, MobileLocalRule.NEW_ONLY, null) }
            assertThrows(TransferFileException.Gone::class.java) { files.openSink(at, MobileLocalRule.NEW_ONLY).restart() }
        }
        assertThrows(TransferFileException.Gone::class.java) { files.openSource(document).read(8u) }
        assertThrows(TransferFileException.Gone::class.java) { files.check(CloudPlace.View("x").encode(), MobileLocalRule.NEW_ONLY, null) }
    }

    @Test
    fun aTakenNameIsOnlyReplacedWhenThatWasChosen() {
        for (rule in listOf(MobileLocalRule.NEW_ONLY, MobileLocalRule.SKIP)) {
            val documents = FakeDocuments().apply { put("a.txt", "old") }
            assertThrows(TransferFileException.Exists::class.java) { files(documents).check(place, rule, 3uL) }
            val sink = files(documents).openSink(place, rule)
            assertThrows(TransferFileException.Exists::class.java) { sink.save("new") }
            sink.discard()
            assertEquals(listOf("a.txt"), documents.names())
            assertEquals("old", documents.text("a.txt"))
        }

        val both = FakeDocuments().apply { put("a.txt", "old") }
        files(both).run {
            check(place, MobileLocalRule.KEEP_BOTH, 3uL)
            openSink(place, MobileLocalRule.KEEP_BOTH).save("new")
        }
        assertEquals("old", both.text("a.txt"))
        assertEquals("new", both.text("a (2).txt"))
        assertEquals(2, both.nodes.size)

        val replaced = FakeDocuments().apply { put("a.txt", "old") }
        files(replaced).openSink(place, MobileLocalRule.REPLACE).save("new")
        assertEquals(listOf("a.txt"), replaced.names())
        assertEquals("new", replaced.text("a.txt"))

        val folder = FakeDocuments().apply { put("a.txt", directory = true) }
        assertThrows(TransferFileException.Exists::class.java) { files(folder).check(place, MobileLocalRule.REPLACE, null) }
    }

    @Test
    fun aNameThatAppearsBeforeTheRenameIsNeverOverwritten() {
        for (rule in listOf(MobileLocalRule.NEW_ONLY, MobileLocalRule.REPLACE)) {
            val documents = FakeDocuments()
            val sink = files(documents).openSink(place, rule)
            documents.beforeRename = {
                documents.beforeRename = {}
                documents.put("a.txt", "other")
            }
            assertThrows(TransferFileException.Exists::class.java) { sink.save("new") }
            sink.discard()
            assertEquals(listOf("a.txt"), documents.names())
            assertEquals("other", documents.text("a.txt"))
        }
    }

    @Test
    fun anInterruptedSaveStartsAgainWithoutALeftover() {
        val documents = FakeDocuments()
        files(documents).openSink(place, MobileLocalRule.NEW_ONLY).run {
            restart()
            write("ha".encodeToByteArray())
        }
        assertEquals(listOf("$key.part"), documents.names())
        // Another process: nothing in memory is left of the first one.
        files(documents).openSink(place, MobileLocalRule.NEW_ONLY).save("whole")
        assertEquals(listOf("a.txt"), documents.names())
        assertEquals("whole", documents.text("a.txt"))
    }

    @Test
    fun twoLivingSinksForOnePlaceDoNotShareATemporaryFile() {
        val documents = FakeDocuments()
        val files = files(documents)
        val first = files.openSink(place, MobileLocalRule.KEEP_BOTH).apply { restart() }
        val second = files.openSink(place, MobileLocalRule.KEEP_BOTH).apply { restart() }
        assertEquals(listOf("$key-2.part", "$key.part"), documents.names())
        first.write("one".encodeToByteArray())
        second.write("two".encodeToByteArray())
        first.finish()
        second.discard()
        assertEquals(listOf("a.txt"), documents.names())
        assertEquals("one", documents.text("a.txt"))
    }

    @Test
    fun anInterruptedReplacementIsRepaired() {
        val lost = FakeDocuments().apply { put("$key.old", "old") }
        assertTrue(files(lost).openSink(place, MobileLocalRule.REPLACE).holds(3uL, digest("old")))
        assertEquals(listOf("a.txt"), lost.names())

        val both = FakeDocuments().apply {
            put("$key.old", "old")
            put("a.txt", "new")
        }
        files(both).openSink(place, MobileLocalRule.REPLACE).discard()
        assertEquals(listOf("a.txt"), both.names())
        assertEquals("new", both.text("a.txt"))
    }

    @Test
    fun aPausedDocumentKeepsItsPlaceAndACancelledOneDisappears() {
        val documents = FakeDocuments()
        val uri = documents.put("picked.txt")
        val fresh = CloudPlace.Document(uri, fresh = true).encode()
        files(documents).openSink(fresh, MobileLocalRule.REPLACE).run {
            restart()
            write("half".encodeToByteArray())
            discard()
        }
        assertEquals("", documents.text("picked.txt"))
        files(documents, removing = true).openSink(fresh, MobileLocalRule.REPLACE).discard()
        assertTrue(documents.nodes.isEmpty())
    }

    @Test
    fun aPausedDocumentKeepsItsPlaceWhileAnotherTransferIsCancelled() {
        val documents = FakeDocuments()
        val uri = documents.put("picked.txt")
        for (fresh in listOf(true, false)) {
            files(documents, removing = true).openSink(CloudPlace.Document(uri, fresh).encode(), MobileLocalRule.REPLACE).run {
                restart()
                write("half".encodeToByteArray())
                discard()
            }
            assertEquals("", documents.text("picked.txt"))
        }
    }

    @Test
    fun anExistingDocumentThatWasNotTouchedStays() {
        val documents = FakeDocuments()
        val existing = CloudPlace.Document(documents.put("picked.txt", "mine")).encode()
        for (removing in listOf(true, false)) {
            files(documents, removing).openSink(existing, MobileLocalRule.REPLACE).discard()
            assertEquals("mine", documents.text("picked.txt"))
        }
        val sink = files(documents, removing = true).openSink(existing, MobileLocalRule.REPLACE)
        sink.save("new")
        sink.discard()
        assertEquals("new", documents.text("picked.txt"))
    }

    @Test
    fun onlyTheSameContentCountsAsPublished() {
        val documents = FakeDocuments().apply {
            put("a.txt", "one")
            put("a (2).txt", "two")
        }
        val files = files(documents)
        assertTrue(files.openSink(place, MobileLocalRule.NEW_ONLY).holds(3uL, digest("one")))
        assertFalse(files.openSink(place, MobileLocalRule.NEW_ONLY).holds(3uL, digest("two")))
        assertTrue(files.openSink(place, MobileLocalRule.KEEP_BOTH).holds(3uL, digest("two")))
        assertFalse(files.openSink(place, MobileLocalRule.KEEP_BOTH).holds(4uL, digest("two")))
        val missing = CloudPlace.InTree("tree", listOf("sub", "a.txt")).encode()
        assertFalse(files.openSink(missing, MobileLocalRule.NEW_ONLY).holds(3uL, digest("one")))
    }

    @Test
    fun aProviderWithoutRenameStillOverwritesNothing() {
        val documents = FakeDocuments(canRename = false)
        files(documents).openSink(place, MobileLocalRule.NEW_ONLY).save("one")
        assertEquals(listOf("a.txt"), documents.names())
        for (rule in listOf(MobileLocalRule.NEW_ONLY, MobileLocalRule.REPLACE)) {
            val sink = files(documents).openSink(place, rule)
            assertThrows(TransferFileException.Exists::class.java) { sink.save("two") }
            sink.discard()
        }
        files(documents).openSink(place, MobileLocalRule.KEEP_BOTH).save("two")
        files(documents).openSink(place, MobileLocalRule.KEEP_BOTH).run {
            restart()
            discard()
        }
        assertEquals(listOf("a (2).txt", "a.txt"), documents.names())
        assertEquals("one", documents.text("a.txt"))
    }

    @Test
    fun foldersAreCreatedOnceAndLargeOnesAreNotReadForEachFile() {
        val documents = FakeDocuments()
        val files = files(documents)
        val folder = CloudPlace.InTree("tree", listOf("sub", "deep")).encode()
        repeat(2) { files.createFolder(folder) }
        assertEquals(listOf("deep", "sub"), documents.names())
        repeat(50) { files.openSink(CloudPlace.InTree("tree", listOf("sub", "deep", "$it.txt")).encode(), MobileLocalRule.NEW_ONLY).save("x") }
        assertEquals(52, documents.nodes.size)
        assertTrue(documents.listings <= 6)

        documents.put("file")
        assertThrows(TransferFileException.Exists::class.java) {
            files(documents).createFolder(CloudPlace.InTree("tree", listOf("file")).encode())
        }
    }

    @Test
    fun aSourceIsReadOnceAndNeverStartsAgainAfterAnError() {
        val documents = FakeDocuments()
        val uri = documents.put("up.txt", "hello")
        val source = files(documents).openSource(CloudPlace.Document(uri).encode())
        assertEquals(5uL, source.size())
        val read = ByteArrayOutputStream()
        while (true) {
            val piece = source.read(2u)
            if (piece.isEmpty()) break
            assertTrue(piece.size <= 2)
            read.write(piece)
        }
        assertEquals("hello", read.toString())
        assertEquals(0, source.read(2u).size)

        val broken = files(documents).openSource(CloudPlace.Document(uri).encode())
        documents.access = false
        assertThrows(TransferFileException.Gone::class.java) { broken.read(2u) }
        documents.access = true
        assertThrows(TransferFileException.Failed::class.java) { broken.read(2u) }
        assertThrows(TransferFileException.Failed::class.java) { files(documents).openSource(place) }
    }

    @Test
    fun errorsLoseTheirPrivateText() {
        assertTrue(cloudFileFailure(SecurityException("name")) is TransferFileException.Gone)
        val failure = cloudFileFailure(IOException("name"))
        assertTrue(failure is TransferFileException.Failed)
        assertFalse("name" in failure.toString())
        assertNull(failure.cause)
    }

    // ---- BLAKE3 ----

    private fun hex(bytes: ByteArray) = bytes.joinToString("") { "%02x".format(it.toInt() and 0xff) }

    @Test
    fun blake3MatchesTheOfficialVectors() {
        val vectors = mapOf(
            0 to "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262",
            64 to "4eed7141ea4a5cd4b788606bd23f46e212af9cacebacdc7d1f4c6dc7f2511b98",
            65 to "de1e5fa0be70df6d2be8fffd0e99ceaa8eb6e8c93a63f2d8d1c30ecb6b263dee",
            1024 to "42214739f095a406f3fc83deb889744ac00df831c10daa55189b5d121c855af7",
            1025 to "d00278ae47eb27b34faecf67b4fe263f82d5412916c1ffd97c8cb7fb814b8444",
            2049 to "5f4d72f40d7a5f82b15ca2b2e44b1de3c2ef86c426c95c1af0b6879522563030",
            31744 to "62b6960e1a44bcc1eb1a611a8d6235b6b4b78f32e7abc4fb4c6cdcce94895c47",
        )
        for ((length, expected) in vectors) {
            val input = ByteArray(length) { (it % 251).toByte() }
            val whole = CloudBlake3().apply { update(input) }.digest()
            assertEquals("length $length", expected, hex(whole))
            val pieces = CloudBlake3()
            var at = 0
            var size = 1
            while (at < length) {
                val count = minOf(size, length - at)
                pieces.update(input, at, count)
                at += count
                size = size * 3 % 1021 + 1
            }
            assertArrayEquals("length $length in pieces", whole, pieces.digest())
        }
        assertEquals("6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85", hex(digest("abc")))
        assertNotEquals(hex(digest("abc")), hex(digest("abd")))
    }
}
