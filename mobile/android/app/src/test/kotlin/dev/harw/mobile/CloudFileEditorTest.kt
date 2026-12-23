package dev.harw.mobile

import java.io.File
import java.io.IOException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import uniffi.harw_mobile_ffi.CloudBrowseException
import uniffi.harw_mobile_ffi.MobileExpectedFile
import uniffi.harw_mobile_ffi.MobileFileChange
import uniffi.harw_mobile_ffi.MobileFileChangeResult
import uniffi.harw_mobile_ffi.MobileFileMatch
import uniffi.harw_mobile_ffi.MobileFileOperation
import uniffi.harw_mobile_ffi.MobileFilePath
import uniffi.harw_mobile_ffi.MobileFileSearch
import uniffi.harw_mobile_ffi.MobileFileText
import uniffi.harw_mobile_ffi.MobileFolderFile
import uniffi.harw_mobile_ffi.MobileFolderFiles
import uniffi.harw_mobile_ffi.MobileLocalRule
import uniffi.harw_mobile_ffi.MobilePathEntry
import uniffi.harw_mobile_ffi.MobileTargetRule
import uniffi.harw_mobile_ffi.MobileTextChange
import uniffi.harw_mobile_ffi.MobileTextPreview
import uniffi.harw_mobile_ffi.MobileTextRebase
import uniffi.harw_mobile_ffi.MobileTransferFailure
import uniffi.harw_mobile_ffi.MobileTrashEntry
import uniffi.harw_mobile_ffi.MobileTrashPage

class CloudFileEditorTest {
    @get:Rule val temporary = TemporaryFolder()

    private val source = CloudFileSource("node-a", "Laptop", false)
    private fun export(access: CloudFileAccess, path: String? = "/srv/books", label: String = "Books") =
        CloudFileExport("share", label, path, access)
    private fun file(path: String, size: Long? = 10) = CloudFileEntry(path, path.substringAfterLast('/'), false, size, "r-$path")
    private fun folder(path: String) = CloudFileEntry(path, path.substringAfterLast('/'), true, null, "r-$path")

    // ---- what is offered ----

    @Test fun changesAreOnlyOfferedWhereThisPhoneMayWrite() {
        val changes = setOf(CloudFileAction.Rename, CloudFileAction.Move, CloudFileAction.Delete, CloudFileAction.Edit)
        for (access in CloudFileAccess.entries) {
            val offered = cloudFileActions(export(access), listOf(file("a.toml")), otherHosts = true)
            assertEquals("$access", if (access == CloudFileAccess.Writable) changes else emptySet<CloudFileAction>(), offered.intersect(changes))
            assertEquals("$access", export(access).sealed, CloudFileAction.Copy in offered)
            assertTrue("$access", offered.containsAll(setOf(CloudFileAction.Open, CloudFileAction.Download, CloudFileAction.SaveAs)))
        }
    }

    @Test fun mixedSelectionsAndNamesThatCanOnlyBeShown() {
        val writable = export(CloudFileAccess.Writable)
        assertEquals(
            setOf(CloudFileAction.Move, CloudFileAction.Delete, CloudFileAction.Copy, CloudFileAction.Download),
            cloudFileActions(writable, listOf(file("a.txt"), folder("b")), otherHosts = true),
        )
        assertFalse(CloudFileAction.Copy in cloudFileActions(writable, listOf(file("a.txt")), otherHosts = false))
        val shown = cloudSealedEntry("sub", MobilePathEntry("", "bad?name", false, false, 1uL, "7"))
        assertFalse(shown.addressable)
        assertTrue(shown.reference.startsWith("\n"))
        assertEquals(setOf(CloudFileAction.CopyPath), cloudFileActions(writable, listOf(shown), otherHosts = true))
        assertEquals(emptySet<CloudFileAction>(), cloudFileActions(writable, listOf(shown, file("a.txt")), otherHosts = true))
        assertEquals(emptySet<CloudFileAction>(), cloudFileActions(writable, emptyList(), otherHosts = true))
    }

    @Test fun onlyTextsOfAHandledSizeCanBeEdited() {
        assertTrue(file("notes.md").canEdit())
        assertTrue(file("Makefile", null).canEdit())
        assertFalse(file("photo.png").canEdit())
        assertFalse(file("big.log", MaxCloudTextBytes + 1).canEdit())
        assertFalse(folder("notes").canEdit())
    }

    @Test fun sealedEntriesKeepTheirExactNameAndCompletePath() {
        val entry = cloudSealedEntry("a/b", MobilePathEntry(" c.txt", "c.txt", true, false, 4uL, "9"))
        assertEquals("a/b/ c.txt", entry.reference)
        assertEquals(" c.txt", entry.label)
        assertEquals("top", cloudSealedEntry(null, MobilePathEntry("top", "top", true, true, null, "1")).reference)
    }

    // ---- refusals ----

    @Test fun everyRefusalOfTheHostKeepsItsOwnMeaning() {
        val expected = mapOf(
            CloudBrowseException.OnionRequired() to CloudFileIssue.OnionRequired,
            CloudBrowseException.InvalidProfile() to CloudFileIssue.InvalidProfile,
            CloudBrowseException.IdentityChanged() to CloudFileIssue.IdentityChanged,
            CloudBrowseException.Offline() to CloudFileIssue.Offline,
            CloudBrowseException.Unsupported() to CloudFileIssue.Unsupported,
            CloudBrowseException.NotShared() to CloudFileIssue.NotShared,
            CloudBrowseException.Revoked() to CloudFileIssue.Revoked,
            CloudBrowseException.Changed() to CloudFileIssue.Changed,
            CloudBrowseException.TooLarge() to CloudFileIssue.TooLarge,
            CloudBrowseException.Busy() to CloudFileIssue.Busy,
            CloudBrowseException.Transfer() to CloudFileIssue.TransferFailed,
            CloudBrowseException.Cancelled() to CloudFileIssue.Cancelled,
            CloudBrowseException.NotWritable() to CloudFileIssue.NotWritable,
            CloudBrowseException.Exists() to CloudFileIssue.Exists,
            CloudBrowseException.NotEmpty() to CloudFileIssue.NotEmpty,
            CloudBrowseException.Reload() to CloudFileIssue.Reload,
            CloudBrowseException.NoSpace() to CloudFileIssue.NoSpace,
            CloudBrowseException.PatchMismatch(12uL) to CloudFileIssue.PatchMismatch,
            CloudBrowseException.CannotKeepAttributes() to CloudFileIssue.CannotKeepAttributes,
            CloudBrowseException.HoldsPrivatePath() to CloudFileIssue.HoldsPrivatePath,
            CloudBrowseException.HiddenContent(3uL) to CloudFileIssue.HiddenContent,
            CloudBrowseException.NoTrash() to CloudFileIssue.NoTrash,
            CloudBrowseException.OutcomeUnknown() to CloudFileIssue.OutcomeUnknown,
            CloudBrowseException.Conflict() to CloudFileIssue.Conflict,
            CloudBrowseException.Unavailable() to CloudFileIssue.Unavailable,
            CloudBrowseException.Unanswered() to CloudFileIssue.Unanswered,
            CloudBrowseException.Locked() to CloudFileIssue.Locked,
            CloudBrowseException.VisitRefused() to CloudFileIssue.VisitRefused,
            CloudBrowseException.Invalid() to CloudFileIssue.Invalid,
        )
        for ((error, issue) in expected) assertEquals(issue, cloudRefusal(error).issue)
        assertEquals(expected.size, expected.values.toSet().size)
        assertEquals(3L, cloudRefusal(CloudBrowseException.HiddenContent(3uL)).count)
        assertEquals(12L, cloudRefusal(CloudBrowseException.PatchMismatch(12uL)).count)
        assertNull(cloudRefusal(CloudBrowseException.Changed()).count)
    }

    @Test fun everyIssueAndFailureHasAText() {
        for (issue in CloudFileIssue.entries) assertNotEquals("$issue", 0, issue.message)
        for (failure in MobileTransferFailure.entries) assertNotEquals("$failure", 0, failure.text)
        assertNotEquals(CloudFileIssue.Unsupported.message, CloudFileIssue.NotAllowedHere.message)
    }

    @Test fun anUncertainChangeIsNeverStartedAsANewOne() {
        val next = CloudFileIssue.entries.associateWith(::cloudChangeNext)
        assertEquals(listOf(CloudFileIssue.Unanswered), next.filterValues { it == CloudChangeNext.AskAgain }.keys.toList())
        assertEquals(
            setOf(CloudFileIssue.OutcomeUnknown, CloudFileIssue.Conflict), next.filterValues { it == CloudChangeNext.LookOnly }.keys,
        )
        assertEquals(setOf(CloudFileIssue.Changed, CloudFileIssue.Reload), next.filterValues { it == CloudChangeNext.Reload }.keys)
        assertEquals(CloudChangeNext.AskHidden, next[CloudFileIssue.HiddenContent])
        assertEquals(CloudChangeNext.AskPermanent, next[CloudFileIssue.NoTrash])
        assertEquals(CloudChangeNext.RefreshAccess, next[CloudFileIssue.NotWritable])
        // These say nothing about a request that was sent before.
        for (issue in listOf(
            CloudFileIssue.Unanswered, CloudFileIssue.Busy, CloudFileIssue.Unavailable, CloudFileIssue.Reload, CloudFileIssue.NotShared,
            CloudFileIssue.Revoked, CloudFileIssue.NotWritable, CloudFileIssue.Offline, CloudFileIssue.Locked, CloudFileIssue.Cancelled,
            CloudFileIssue.Unsupported,
        )) assertFalse("$issue", cloudAnswersRepeat(issue))
        assertTrue(cloudAnswersRepeat(CloudFileIssue.Changed))
        assertTrue(cloudAnswersRepeat(CloudFileIssue.OutcomeUnknown))
    }

    @Test fun aRefusedDeletionIsOnlyWidenedForItsOwnEntry() {
        fun act(path: String) = CloudAct.Change(
            MobileFilePath("share", path), MobileExpectedFile.Revision("1", null), MobileFileOperation.Delete(false, false),
        )
        val batch = CloudBatch("node-a", listOf(act("a"), act("b")))
        val widened = requireNotNull(batch.first { it.copy(includeHidden = true) })
        assertEquals(MobileFileOperation.Delete(false, true), (widened.acts[0] as CloudAct.Change).operation)
        assertEquals(act("b"), widened.acts[1])
        assertEquals(0, widened.done)
        assertEquals(1, widened.copy(acts = widened.acts.drop(1)).done)
    }

    @Test fun whatIsThereNowDecidesAboutAnUncertainText() {
        assertEquals(CloudOutcome.Saved, cloudOutcome("old", "new", "new"))
        assertEquals(CloudOutcome.NotSaved, cloudOutcome("old", "new", "old"))
        assertEquals(CloudOutcome.Changed, cloudOutcome("old", "new", "other"))
    }

    // ---- places and names ----

    @Test fun strongSharesAreNamedAsSuch() {
        fun strong(path: String?, label: String = "Books") = cloudWritingIsStrong(export(CloudFileAccess.MayAllow, path, label))
        for (path in listOf(null, "/", "/root", "/root/", "/home", "/Users", "/home/ann", "/Users/ann/")) assertTrue("$path", strong(path))
        for (path in listOf("/srv/books", "/home/ann/books", "/data")) assertFalse(path, strong(path))
        assertTrue(strong("/srv/x", "Home"))
        assertTrue(strong("/srv/x", "Filesystem"))
    }

    @Test fun theCommandNamesExactlyThisPhoneAndShare() {
        val command = cloudAllowCommand(export(CloudFileAccess.ReadOnly), CloudFileDevice("phone-1", "ab".repeat(32)))
        assertTrue(command.contains("--export share "))
        assertTrue(command.contains("--recipient phone-1=" + "ab".repeat(32)))
        assertTrue(command.endsWith("--confirm"))
    }

    @Test fun remoteNamesAreTakenExactlyOrNotAtAll() {
        for (name in listOf("a", " a ", "ä.txt", ".hidden", "a\\b", "x".repeat(255))) assertEquals(name, cloudRemoteName(name))
        for (name in listOf(null, "", ".", "..", "a/b", "a\nb", "a\u0000", "x".repeat(256), "ä".repeat(128), "\ud83d")) {
            assertNull("$name", cloudRemoteName(name))
        }
    }

    @Test fun aFolderIsNotMovedIntoItselfOrToWhereItIs() {
        assertFalse(cloudMoveFits(listOf(folder("a")), "a"))
        assertFalse(cloudMoveFits(listOf(folder("a")), "a/b"))
        assertFalse(cloudMoveFits(listOf(folder("a")), null))
        assertTrue(cloudMoveFits(listOf(folder("a")), "ab"))
        assertTrue(cloudMoveFits(listOf(file("a/x"), file("a/y")), null))
    }

    @Test fun aFolderKeepsItsPlaceOnlyWhereItsReferencesStayValid() {
        val sealed = CloudFolder(source, export(CloudFileAccess.ReadOnly)).at("a/b")
        assertEquals(listOf(null, "a", "a/b"), sealed.crumbs.map { it.id })
        assertEquals("/srv/books/a/b/c.txt", sealed.copyPath(file("a/b/c.txt")))
        val writable = sealed.on(export(CloudFileAccess.Writable))
        assertEquals(sealed.crumbs, writable.crumbs)
        assertEquals(1, sealed.on(export(CloudFileAccess.Limited)).crumbs.size)
        val opaque = requireNotNull(CloudFolder(source, export(CloudFileAccess.OldHost)).child(CloudFileEntry("id-1", "a", true, null, "")))
        assertEquals("a", opaque.on(export(CloudFileAccess.ReadOnly)).crumbs.last().id)
    }

    @Test fun pagesKeepEarlierEntriesAndWhatWasLeftOut() {
        val first = CloudFilePage(listOf(file("a")), "1", leftOut = true)
        val second = first.append(CloudFilePage(listOf(file("b")), null, concealed = true), setOf("1"))
        assertEquals(listOf("a", "b"), second.entries.map { it.reference })
        assertTrue(second.leftOut)
        assertTrue(second.concealed)
        assertNull(second.nextCursor)
    }

    @Test fun resultsForNamesAndContentsAreShownOnce() {
        fun match(path: String, line: ULong?) = MobileFileMatch(path, path, false, 1uL, "1", line, line?.let { "text" })
        val both = cloudFound(listOf(
            MobileFileSearch(listOf(match("a", 3uL), match("b", 1uL)), true, false), MobileFileSearch(listOf(match("a", null)), false, true),
        ))
        assertEquals(listOf("a", "b"), both.matches.map { it.path })
        assertEquals(3uL, both.matches.first().line)
        assertFalse(both.complete)
        assertTrue(both.leftOut)
    }

    // ---- plans ----

    private val tree = MobileFolderFiles(
        listOf("top/sub", "top/Sub"),
        listOf(MobileFolderFile("top/x", 1uL, "1"), MobileFolderFile("top/sub/y", 2uL, "2"), MobileFolderFile("top/Sub/z", null, "3")), false, 0uL,
    )

    @Test fun aDownloadGivesEveryEntryItsOwnPlace() {
        val plan = cloudDownloadPlan("node-a", "share", "content://t", "top", listOf(folder("top"), file("dir/top")), mapOf("top" to tree))
        assertEquals(3, plan.folders.size)
        assertEquals(CloudPlace.InTree("content://t", listOf("top")).encode(), plan.folders.first())
        assertEquals(listOf("top/x", "top/sub/y", "top/Sub/z", "dir/top"), plan.files.map { it.origin.path })
        val places = plan.folders + plan.files.map { it.place }
        assertEquals(places.size, places.toSet().size)
        assertTrue(plan.files.all { it.rule == MobileLocalRule.KEEP_BOTH && it.origin.export == "share" })
        assertNull(plan.files[2].size)
        assertEquals("2", plan.files[1].revision)
    }

    @Test fun anUploadCountsNamesThatTheHostCannotTake() {
        val plan = cloudUploadPlan("node-a", "share", "in", "photos", listOf(
            CloudUploadItem(listOf("p")), CloudUploadItem(listOf("p", "a.txt"), "place-1"), CloudUploadItem(listOf("p", "a.txt"), "place-2"),
            CloudUploadItem(listOf("p", null), "place-3"), CloudUploadItem(listOf("p", "x/y"), "place-4"),
        ))
        assertEquals(2, plan.unusable)
        val upload = requireNotNull(plan.upload)
        assertEquals(listOf("in/p"), upload.folders.map { it.path })
        assertEquals(listOf("in/p/a.txt", "in/p/a (2).txt"), upload.files.map { it.target.path })
        assertTrue(upload.files.all { it.rule == MobileTargetRule.KeepBoth })
        assertNull(cloudUploadPlan("node-a", "share", null, "x", listOf(CloudUploadItem(listOf(".."), "place"))).upload)
    }

    @Test fun aCopyKeepsTheShapeBelowTheChosenEntries() {
        val plan = cloudCopyPlan(
            "node-a" to "share", "node-b" to "other", "into", "2",
            listOf(folder("dir/top"), file("dir/f")),
            mapOf("dir/top" to MobileFolderFiles(listOf("dir/top/s"), listOf(MobileFolderFile("dir/top/s/y", 2uL, "2")), false, 0uL)),
        )
        assertEquals("node-a" to "node-b", plan.from to plan.to)
        assertEquals(listOf("into/top", "into/top/s"), plan.folders.map { it.path })
        assertEquals(listOf("into/top/s/y", "into/f"), plan.files.map { it.target.path })
        assertEquals(listOf("dir/top/s/y", "dir/f"), plan.files.map { it.origin.path })
        assertTrue(plan.files.all { it.target.export == "other" && it.origin.export == "share" && it.rule == MobileTargetRule.KeepBoth })
    }

    // ---- the text ----

    @Test fun blocksAreAlwaysExactlyTheText() {
        val samples = listOf(
            "", "a", "\n", "a\n", "\n\n", "a\r\nb\r\n", "a\r\nb\n", "a\rb", "\r\n",
            "\ud83d\ude00".repeat(20_000), "x" + "\ud83d\ude00".repeat(20_000) + "\nend", "line\n".repeat(3000), "line\r\n".repeat(3000),
            "x".repeat(16 * 1024) + "\n" + "y".repeat(16 * 1024 + 1),
        )
        for ((index, sample) in samples.withIndex()) {
            val text = CloudEditText(sample)
            assertEquals("sample $index", sample, text.text())
            assertEquals("sample $index", sample.encodeToByteArray().size.toLong(), text.bytes)
            assertEquals("sample $index", text.blocks.size, text.blocks.map { it.id }.toSet().size)
            for (block in text.blocks) {
                assertTrue("sample $index", block.text.length <= 16 * 1024 && block.text.count { it == '\n' } <= 400)
                assertFalse("sample $index", block.text.lastOrNull()?.isHighSurrogate() == true)
            }
        }
        assertFalse(CloudEditText("a\r\nb\r\n").blocks.any { '\r' in it.text })
        assertTrue(CloudEditText("a\r\nb\n").blocks.any { '\r' in it.text })
    }

    @Test fun editsSplitJoinUndoAndRedo() {
        val text = CloudEditText("one\r\ntwo\r\n")
        assertNull(text.edit(0, "one\ntwo!\n", 8, now = 1_000))
        text.edit(0, "one\ntwo!!\n", 9, now = 1_500)
        assertEquals("one\r\ntwo!!\r\n", text.text())
        text.edit(0, "one\ntwo!!?\n", 10, now = 9_000)
        assertEquals("one\r\ntwo!!?\r\n".length.toLong(), text.bytes)
        text.undo()
        assertEquals("one\r\ntwo!!\r\n", text.text())
        text.undo()
        assertEquals("one\r\ntwo\r\n", text.text())
        assertFalse(text.canUndo)
        text.redo()
        text.redo()
        assertEquals("one\r\ntwo!!?\r\n", text.text())
        assertFalse(text.canRedo)

        val pasted = "line\n".repeat(2000) + "end"
        val cursor = requireNotNull(text.edit(0, pasted, pasted.length, now = 20_000))
        assertTrue(text.blocks.size > 1)
        assertEquals(text.blocks.last().id, cursor.block)
        assertEquals(text.blocks.last().text.length, cursor.offset)
        assertEquals(pasted.replace("\n", "\r\n"), text.text())
        val before = text.blocks.size
        text.join(1, now = 30_000)
        assertEquals(before - 1, text.blocks.size)
        assertEquals(pasted.replace("\n", "\r\n").length - 2, text.text().length)
        text.undo()
        assertEquals(pasted.replace("\n", "\r\n"), text.text())
        assertNull(text.join(0))
    }

    // ---- unsaved texts ----

    private fun store(root: File, key: ByteArray? = ByteArray(32) { it.toByte() }) =
        CloudDraftStore(root, { key?.copyOf() ?: throw IOException() })

    private val draftKey = CloudDraftKey("phone/owner", "node-a", "share", "dir/a.txt")
    private fun draft(pending: CloudPending? = null, key: CloudDraftKey = draftKey) =
        CloudDraft(key, "Laptop", 5, "old\n", "7", byteArrayOf(1, 2), "new\ud83d\ude00\n", pending)
    private fun CloudDraftStore.found(key: CloudDraftKey = draftKey) = (load(key) as CloudDraftLoad.Found).draft

    @Test fun aDraftComesBackOnlyForItsOwnerAndPath() {
        val root = temporary.newFolder()
        val store = store(root)
        store.save(draft())
        val read = store.found()
        assertEquals("new\ud83d\ude00\n", read.text)
        assertEquals("old\n", read.base)
        assertEquals("7", read.revision)
        assertArrayEquals(byteArrayOf(1, 2), read.digest)
        assertNull(read.pending)
        for (other in listOf(
            draftKey.copy(owner = "phone/other"), draftKey.copy(source = "node-b"), draftKey.copy(export = "x"), draftKey.copy(path = "a.txt"),
        )) assertEquals(CloudDraftLoad.Missing, store.load(other))
        assertEquals(listOf(draftKey), store.list("phone/owner").map { it.head?.key })
        assertTrue(store.list("phone/other").isEmpty())
        assertFalse(root.walk().any { it.isFile && it.readBytes().decodeToString().contains("new") })
        assertFalse(root.walk().any { "a.txt" in it.name || "node-a" in it.name })

        val file = root.walk().single { it.name.endsWith(".aes") }
        store.save(draft(key = draftKey.copy(path = "b.txt")))
        val second = root.walk().single { it.name.endsWith(".aes") && it != file }
        file.copyTo(second, overwrite = true)
        assertEquals(CloudDraftLoad.Unreadable, store.load(draftKey.copy(path = "b.txt")))
        store.delete(draftKey)
        assertEquals(CloudDraftLoad.Missing, store.load(draftKey))
        store.eraseSource("phone/owner", "node-a")
        assertTrue(store.list("phone/owner").isEmpty())
    }

    @Test fun damagedDraftsStayUntilTheyAreRemoved() {
        val root = temporary.newFolder()
        val store = store(root)
        store.save(draft())
        assertEquals(CloudDraftLoad.Unreadable, store(root, key = null).load(draftKey))
        assertEquals(CloudDraftLoad.Unreadable, store(root, ByteArray(32)).load(draftKey))
        val file = root.walk().single { it.name.endsWith(".aes") }
        val bytes = file.readBytes()
        bytes[bytes.lastIndex] = (bytes.last().toInt() xor 1).toByte()
        file.writeBytes(bytes)
        assertEquals(CloudDraftLoad.Unreadable, store.load(draftKey))
        val item = store.list("phone/owner").single()
        assertNull(item.head)
        assertThrows(IllegalArgumentException::class.java) { store.remove("phone/other", item) }
        store.remove("phone/owner", item)
        assertEquals(CloudDraftLoad.Missing, store.load(draftKey))
        assertFalse(root.walk().any { it.isFile })
    }

    @Test fun draftsThatCannotBeListedAreNotCalledNone() {
        assertTrue(store(File(temporary.newFolder(), "missing")).list("phone/owner").isEmpty())
        assertThrows(IOException::class.java) { store(temporary.newFile()).list("phone/owner") }
    }

    @Test fun whatWasSentComesBackIdentical() {
        val store = store(temporary.newFolder())
        val digest = byteArrayOf(9, 8)
        val target = MobileFilePath("share", "dir/a.txt")
        val operations = listOf(
            MobileFileOperation.EditText(MobileTextChange.Exact("old", "new", true)),
            MobileFileOperation.EditText(MobileTextChange.Patch("@@ -1 +1 @@")),
            MobileFileOperation.EditText(MobileTextChange.Full("new\n")), MobileFileOperation.CreateFile("copy"),
        )
        for (operation in operations) for (unknown in listOf(false, true)) {
            val change = MobileFileChange("id-1", target, MobileExpectedFile.Revision("7", digest), operation)
            store.save(draft(CloudPending.Change(change, unknown)))
            val read = store.found().pending as CloudPending.Change
            assertEquals(unknown, read.unknown)
            assertEquals("id-1", read.change.changeId)
            assertEquals(target, read.change.target)
            assertEquals(operation, read.change.operation)
            val expected = read.change.expected as MobileExpectedFile.Revision
            assertEquals("7", expected.revision)
            assertArrayEquals(digest, expected.digest)
        }
        val absent = MobileFileChange("id-2", target, MobileExpectedFile.Absent, MobileFileOperation.CreateFile(""))
        store.save(draft(CloudPending.Change(absent)))
        assertEquals(CloudPending.Change(absent), store.found().pending)
        assertTrue(store.list("phone/owner").single().head?.pending == true)
    }

    @Test fun anUploadFileGoesWithItsDraft() {
        val root = temporary.newFolder()
        val store = store(root)
        val name = "1" + CloudDraftStore.UploadEnd
        val sent = CloudPending.Upload("dir/a.txt", create = false, file = name, transfer = null)
        val file = store.saveUpload(draft(sent), name, "text".encodeToByteArray())
        assertEquals("text", file.readText())
        store.list("phone/owner")
        assertTrue(file.isFile)
        store.save(draft(sent.copy(transfer = "t-1")))
        assertEquals(sent.copy(transfer = "t-1"), store.found().pending)
        store.save(draft())
        store.list("phone/owner")
        assertFalse(file.exists())
    }

    @Test fun aFailedCleanUpIsNamedButNeverReplacesTheError() {
        val folder = temporary.newFolder()
        val left = File(folder, "left.new").apply { writeText("x") }
        val error = IOException("write")
        discardAfter(error, left)
        assertFalse(left.exists())
        // Nothing was written yet: that is no failure.
        discardAfter(error, left)
        assertEquals(0, error.suppressed.size)
        // A folder with content cannot be removed.
        File(folder, "kept").writeText("x")
        discardAfter(error, folder)
        assertTrue(folder.isDirectory)
        assertEquals(1, error.suppressed.size)
    }

    @Test fun aFailedUploadFileKeepsItsFirstErrorAndTheDraft() {
        val store = store(temporary.newFolder())
        val name = "1" + CloudDraftStore.UploadEnd
        val sent = CloudPending.Upload("dir/a.txt", create = false, file = name, transfer = null)
        val file = store.saveUpload(draft(sent), name, "text".encodeToByteArray())
        assertTrue(file.delete())
        assertTrue(File(file, "inside").mkdirs())
        val error = assertThrows(java.io.FileNotFoundException::class.java) {
            store.saveUpload(draft(sent), name, "text".encodeToByteArray())
        }
        assertTrue(error.suppressed.single() is java.nio.file.DirectoryNotEmptyException)
        assertEquals(sent, store.found().pending)
    }

    // ---- saving ----

    /** Only one text file. [answers] are used one after another, and null means that it worked. */
    private class Host(var now: String, vararg answers: CloudFileIssue?) : CloudFilesSources {
        private val answers = ArrayDeque(answers.toList())
        val changes = mutableListOf<MobileFileChange>()
        /** Why the present text cannot be read. */
        @Volatile var unreadable: CloudFileIssue? = null
        private var ids = 0
        override val transfers: CloudTransfers get() = error("unused")
        override val owner = "phone/owner"
        override suspend fun text(sourceId: String, path: MobileFilePath): MobileFileText {
            unreadable?.let { throw CloudFileException(it) }
            return MobileFileText("r-${now.length}", now.encodeToByteArray(), now)
        }
        override suspend fun change(sourceId: String, change: MobileFileChange): MobileFileChangeResult {
            changes += change
            answers.removeFirstOrNull()?.let { throw CloudFileException(it) }
            now = ((change.operation as MobileFileOperation.EditText).change as MobileTextChange.Full).text
            return MobileFileChangeResult(change.changeId, change.target, "r-${now.length}", now.encodeToByteArray(), null)
        }
        override suspend fun newChangeId(sourceId: String) = "id-${++ids}"
        override suspend fun preview(sourceId: String, old: String, new: String) = MobileTextPreview("-$old+$new", 1uL, 1uL, false)
        override suspend fun smallest(sourceId: String, old: String, new: String): MobileTextChange = MobileTextChange.Full(new)
        override suspend fun rebase(sourceId: String, base: String, mine: String, theirs: String): MobileTextRebase =
            MobileTextRebase.Conflicts(1uL, 1uL)

        override suspend fun device(): CloudFileDevice = error("unused")
        override suspend fun sources(): List<CloudFileSource> = error("unused")
        override suspend fun addProfile(document: String): Unit = error("unused")
        override suspend fun forget(sourceId: String): Unit = error("unused")
        override suspend fun exports(sourceId: String): List<CloudFileExport> = error("unused")
        override suspend fun directory(
            sourceId: String, export: CloudFileExport, directory: String?, hidden: Boolean, cursor: String?,
        ): CloudFilePage = error("unused")
        override suspend fun open(sourceId: String, exportId: String, entry: String, revision: String): CloudFileStream = error("unused")
        override suspend fun stat(sourceId: String, path: MobileFilePath): MobilePathEntry = error("unused")
        override suspend fun search(
            sourceId: String, export: CloudFileExport, path: String?, name: String?, text: String?,
        ): MobileFileSearch = error("unused")
        override suspend fun trash(sourceId: String, export: CloudFileExport, after: String?): MobileTrashPage = error("unused")
        override suspend fun tree(sourceId: String, path: MobileFilePath): MobileFolderFiles = error("unused")
        override suspend fun restore(sourceId: String, changeId: String, entry: MobileTrashEntry, to: String?): MobileFileChangeResult = error("unused")
        override suspend fun purge(sourceId: String, changeId: String, entry: MobileTrashEntry): MobileFileChangeResult = error("unused")
        override suspend fun emptyTrash(sourceId: String, changeId: String, newest: MobileTrashEntry, count: Int): MobileFileChangeResult = error("unused")
        override suspend fun allowWriting(sourceId: String, export: CloudFileExport): Unit = error("unused")
        override fun close() = Unit
    }

    private fun CoroutineScope.editor(host: Host, drafts: CloudDraftStore) = CloudFileEditor(
        host, drafts, this, { true }, { it.path }, source, export(CloudFileAccess.Writable), "dir/a.txt",
    )

    private suspend inline fun <reified T : CloudEditorState> CloudFileEditor.reaches(): T = withTimeout(10_000) {
        while (state !is T) delay(2)
        state as T
    }

    private suspend fun CloudFileEditor.type(text: String) {
        reaches<CloudEditorState.Editing>()
        // The end of the last action comes right after its state.
        delay(20)
        edit(0, text, text.length)
        review()
        reaches<CloudEditorState.Review>()
        delay(20)
        save()
    }

    @Test fun withoutAnAnswerOnlyTheIdenticalChangeIsSent() = runBlocking {
        val root = temporary.newFolder()
        val host = Host("old", CloudFileIssue.Unanswered, CloudFileIssue.Busy, null)
        val first = editor(host, store(root))
        first.open()
        first.type("new")
        first.reaches<CloudEditorState.Unanswered>()
        first.edit(0, "newer", 5)
        assertEquals("new", first.blocks.single().text)
        first.close()

        // As after the end of the process: only the draft is left.
        val second = editor(host, store(root))
        second.open()
        second.reaches<CloudEditorState.Unanswered>()
        assertEquals(1, host.changes.size)
        delay(20)
        second.checkAgain()
        withTimeout(10_000) { while ((second.state as? CloudEditorState.Unanswered)?.reason != CloudFileIssue.Busy) delay(2) }
        delay(20)
        second.checkAgain()
        second.reaches<CloudEditorState.Editing>()
        withTimeout(10_000) { while (second.notice != R.string.cloud_edit_saved) delay(2) }
        assertEquals(3, host.changes.size)
        assertEquals(listOf("id-1"), host.changes.map { it.changeId }.distinct())
        assertEquals(1, host.changes.map { it.operation }.distinct().size)
        assertEquals("new", host.now)
        assertFalse(second.unsaved)
        assertTrue(store(root).list("phone/owner").isEmpty())
        second.close()
    }

    @Test fun lockedKeysAndAnOlderHostDoNotAnswerForAnEarlierChange() = runBlocking {
        val root = temporary.newFolder()
        val host = Host("old", CloudFileIssue.Unanswered, CloudFileIssue.Locked, CloudFileIssue.Unsupported, null)
        val editor = editor(host, store(root))
        editor.open()
        editor.type("new")
        editor.reaches<CloudEditorState.Unanswered>()
        for (reason in listOf(CloudFileIssue.Locked, CloudFileIssue.Unsupported)) {
            delay(20)
            editor.checkAgain()
            withTimeout(10_000) { while ((editor.state as? CloudEditorState.Unanswered)?.reason != reason) delay(2) }
            val kept = store(root).found().pending as CloudPending.Change
            assertEquals("id-1", kept.change.changeId)
            assertFalse(kept.unknown)
        }
        delay(20)
        editor.checkAgain()
        withTimeout(10_000) { while (editor.notice != R.string.cloud_edit_saved) delay(2) }
        assertEquals(listOf("id-1"), host.changes.map { it.changeId }.distinct())
        assertEquals("new", host.now)
        editor.close()
    }

    @Test fun anUnknownOutcomeStaysOpenUntilTheTextCanBeRead() = runBlocking {
        val root = temporary.newFolder()
        val host = Host("old", CloudFileIssue.OutcomeUnknown)
        val editor = editor(host, store(root))
        editor.open()
        editor.reaches<CloudEditorState.Editing>()
        host.unreadable = CloudFileIssue.Locked
        editor.type("new")
        assertEquals(CloudFileIssue.Locked, editor.reaches<CloudEditorState.Unknown>().reason)
        host.unreadable = CloudFileIssue.Unsupported
        delay(20)
        editor.lookAgain()
        withTimeout(10_000) { while ((editor.state as? CloudEditorState.Unknown)?.reason != CloudFileIssue.Unsupported) delay(2) }
        val kept = store(root).found().pending as CloudPending.Change
        assertEquals("id-1", kept.change.changeId)
        assertTrue(kept.unknown)
        host.unreadable = null
        delay(20)
        editor.lookAgain()
        withTimeout(10_000) { while (editor.notice != R.string.cloud_edit_not_saved) delay(2) }
        assertEquals(1, host.changes.size)
        editor.close()
    }

    @Test fun aTextThatCouldNotBeKeptIsWrittenTheNextTime() = runBlocking {
        val root = temporary.newFolder()
        var broken = true
        val drafts = CloudDraftStore(root, { if (broken) throw IOException() else ByteArray(32) { it.toByte() } })
        val editor = editor(Host("old"), drafts)
        editor.open()
        editor.reaches<CloudEditorState.Editing>()
        editor.edit(0, "new", 3)
        editor.keep()
        withTimeout(10_000) { while (!editor.notKept) delay(2) }
        broken = false
        editor.keep()
        withTimeout(10_000) { while (editor.notKept) delay(2) }
        assertEquals("new", store(root).found().text)
        editor.close()
    }

    @Test fun anUnknownOutcomeOnlyLeadsToReading() = runBlocking {
        val host = Host("old", CloudFileIssue.OutcomeUnknown)
        val editor = editor(host, store(temporary.newFolder()))
        editor.open()
        editor.type("new")
        withTimeout(10_000) { while (editor.notice != R.string.cloud_edit_not_saved) delay(2) }
        assertEquals(1, host.changes.size)
        assertEquals("new", editor.blocks.single().text)
        assertTrue(editor.unsaved)
        delay(20)
        editor.review()
        editor.reaches<CloudEditorState.Review>()
        delay(20)
        editor.save()
        withTimeout(10_000) { while (editor.notice != R.string.cloud_edit_saved) delay(2) }
        assertEquals(listOf("id-1", "id-2"), host.changes.map { it.changeId })
        editor.close()
    }

    @Test fun aFileThatChangedMeanwhileIsNotOverwritten() = runBlocking {
        val host = Host("old", CloudFileIssue.Changed)
        val root = temporary.newFolder()
        val editor = editor(host, store(root))
        editor.open()
        editor.reaches<CloudEditorState.Editing>()
        host.now = "theirs"
        editor.type("new")
        val conflict = editor.reaches<CloudEditorState.Conflict>()
        assertEquals("theirs", conflict.theirs?.text)
        assertTrue(conflict.rebase is MobileTextRebase.Conflicts)
        assertEquals("theirs", host.now)
        assertEquals(1, host.changes.size)
        editor.close()
        assertEquals("new", store(root).found().text)
    }
}
