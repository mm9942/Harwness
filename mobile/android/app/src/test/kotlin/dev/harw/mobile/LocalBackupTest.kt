package dev.harw.mobile

import com.google.gson.JsonNull
import com.google.gson.JsonParser
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.IOException
import java.io.RandomAccessFile
import java.nio.file.Files
import java.nio.file.attribute.PosixFilePermission
import java.security.MessageDigest
import java.util.zip.ZipEntry
import java.util.zip.ZipOutputStream
import javax.crypto.AEADBadTagException
import javax.crypto.Cipher
import javax.crypto.SecretKeyFactory
import javax.crypto.spec.GCMParameterSpec
import javax.crypto.spec.PBEKeySpec
import javax.crypto.spec.SecretKeySpec
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertThrows
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

class LocalBackupTest {
    @get:Rule val files = TemporaryFolder()
    private val password = "local backup passphrase".toCharArray()
    private val provider = "profiles/default/providers/provider.toml"
    private val transcript = "state/local-host/sessions/chat.jsonl"
    private val hostedRecord = "state/local-host/host/hosted-sessions/chat.json"
    private val metadata = "state/local-host/sessions/chat.meta.json"
    private val chatSelections = "profiles/default/chat-uias.json"

    @Test
    fun restoringChatsPreservesLocalSelectionsForConflictingHistories() {
        val source = files.newFolder()
        val target = files.newFolder()
        write(source, transcript, "old chat")
        write(source, "state/local-host/sessions/other.jsonl", "other chat")
        write(source, chatSelections, """
            {"sessions":{"chat":"uia-old","other":"uia-new"},
             "models":{"chat":"api/old","other":"api/new"},"caption_chats":["chat","other"]}
        """.trimIndent())
        write(target, transcript, "current chat")
        write(target, chatSelections, """{"sessions":{"chat":"uia-current"},"models":{},"caption_chats":[]}""")

        restore(target, LocalBackup.encode(source, password))

        val selections = JsonParser.parseString(File(target, chatSelections).readText()).asJsonObject
        assertEquals("current chat", File(target, transcript).readText())
        assertEquals("uia-current", selections.getAsJsonObject("sessions").get("chat").asString)
        assertFalse(selections.getAsJsonObject("models").has("chat"))
        assertEquals("uia-new", selections.getAsJsonObject("sessions").get("other").asString)
        assertEquals("api/new", selections.getAsJsonObject("models").get("other").asString)
        assertEquals(listOf("other"), selections.getAsJsonArray("caption_chats").map { it.asString })
    }

    @Test
    fun restoringMemoryProfilesKeepsOptOutsAndProtectsConflictingChats() {
        val source = files.newFolder()
        val target = files.newFolder()
        write(source, transcript, "old chat")
        write(target, transcript, "current chat")
        write(source, "state/local-host/sessions/fresh.jsonl", "fresh chat")
        write(source, "state/local-host/sessions/same.jsonl", "same chat")
        write(target, "state/local-host/sessions/same.jsonl", "same chat")
        write(source, chatSelections, """
            {"profiles":{"chat":"no_memory","fresh":"no_memory","same":"no_memory",
             "keep":"local_independent","unknown":"future_profile","future":"local_independent"}}
        """.trimIndent())
        write(target, chatSelections, """
            {"profiles":{"chat":"local_independent","same":"local_independent",
             "keep":"no_memory","unknown":"no_memory","future":"future_profile"}}
        """.trimIndent())

        restore(target, LocalBackup.encode(source, password))

        val profiles = JsonParser.parseString(File(target, chatSelections).readText()).asJsonObject
            .getAsJsonObject("profiles")
        assertEquals("local_independent", profiles.get("chat").asString)
        assertEquals("no_memory", profiles.get("fresh").asString)
        assertEquals("no_memory", profiles.get("same").asString)
        assertEquals("no_memory", profiles.get("keep").asString)
        assertEquals("no_memory", profiles.get("unknown").asString)
        assertEquals("future_profile", profiles.get("future").asString)
    }

    @Test
    fun restoringWithoutExistingAssignmentsStillSkipsConflictingChatProfiles() {
        val source = files.newFolder()
        val target = files.newFolder()
        write(source, transcript, "old chat")
        write(target, transcript, "different chat")
        write(source, "state/local-host/sessions/fresh.jsonl", "fresh chat")
        write(source, chatSelections, """{"profiles":{"chat":"no_memory","fresh":"no_memory"}}""")

        restore(target, LocalBackup.encode(source, password))

        val profiles = JsonParser.parseString(File(target, chatSelections).readText()).asJsonObject
            .getAsJsonObject("profiles")
        assertFalse(profiles.has("chat"))
        assertEquals("no_memory", profiles.get("fresh").asString)
    }

    @Test
    fun restoringUiaModelsKeepsCurrentEntriesAndIgnoresChatConflicts() {
        val source = files.newFolder()
        val target = files.newFolder()
        write(source, transcript, "old chat")
        write(source, chatSelections, """
            {"uia_models":{"uia-a":{"model":"api/old","effort":"low"},
             "uia-b":{"model":"api/new","effort":null},"chat":{"model":"api/key","effort":null}}}
        """.trimIndent())
        write(target, transcript, "current chat")
        write(target, chatSelections, """{"uia_models":{"uia-a":{"model":"api/current","effort":null}}}""")

        restore(target, LocalBackup.encode(source, password))

        val models = JsonParser.parseString(File(target, chatSelections).readText()).asJsonObject
            .getAsJsonObject("uia_models")
        assertEquals("current chat", File(target, transcript).readText())
        assertEquals(setOf("uia-a", "uia-b", "chat"), models.keySet())
        // The current entry wins as a whole; the saved effort is not mixed in.
        assertEquals("api/current", models.getAsJsonObject("uia-a").get("model").asString)
        assertEquals(JsonNull.INSTANCE, models.getAsJsonObject("uia-a").get("effort"))
        assertEquals("api/new", models.getAsJsonObject("uia-b").get("model").asString)
        assertEquals("api/key", models.getAsJsonObject("chat").get("model").asString)
    }

    @Test
    fun restoresProviderModelCapabilitiesAndContextWindows() {
        val source = files.newFolder()
        val target = files.newFolder()
        val model = "models/provider--family_model.toml"
        val metadata = "id = \"family/model\"\nprovider = \"provider\"\ncontext_window = 65536\ninput_types = [\"text\", \"image\"]\n"
        write(source, model, metadata)
        write(source, "models/unrelated.toml", "unsupported")
        write(source, "models/own-model.gguf", "model bytes")

        assertEquals(1, restore(target, LocalBackup.encode(source, password)))
        assertEquals(metadata, File(target, model).readText())
        assertFalse(File(target, "models/unrelated.toml").exists())
        assertFalse(File(target, "models/own-model.gguf").exists())
    }

    @Test
    fun copiesProviderSettingsAndChatsWithMetadata() {
        val source = files.newFolder()
        val target = files.newFolder()
        write(source, provider, "model = \"example\"")
        write(source, transcript, "{\"message\":\"example\"}")
        write(source, metadata, "{}")
        val selections = """{"sessions":{"chat":"uia-example"},"models":{"chat":"local-gguf/own-qwen"},"caption_chats":["chat"]}"""
        write(source, chatSelections, selections)
        write(source, "profiles/default/agents/uia-example/system.md", "Example UIA")
        write(source, "profiles/default/agents/uia-example/definition.toml", "title = \"Example\"")
        write(source, "profiles/default/agents/worker/agent.toml", "unrelated")
        write(source, hostedRecord, "{\"session_id\":\"chat\"}")
        write(source, "state/local-host/sessions/chat.lease", "transient")
        write(source, "profiles/default/config.toml", "default_provider = \"provider\"")
        val archive = LocalBackup.encode(source, password)

        assertEquals(8, restore(target, archive))
        assertEquals("model = \"example\"", File(target, provider).readText())
        assertEquals("{\"message\":\"example\"}", File(target, transcript).readText())
        assertEquals("{}", File(target, metadata).readText())
        assertEquals(selections, File(target, chatSelections).readText())
        assertEquals("{\"session_id\":\"chat\"}", File(target, hostedRecord).readText())
        assertFalse(File(target, "state/local-host/sessions/chat.lease").exists())
        assertFalse(File(target, "profiles/default/agents/worker/agent.toml").exists())
        assertEquals("Example UIA", File(target, "profiles/default/agents/uia-example/system.md").readText())
        assertEquals("default_provider = \"provider\"", File(target, "profiles/default/config.toml").readText())

        write(target, transcript, "newer chat")
        assertEquals(5, restore(target, archive))
        assertEquals("newer chat", File(target, transcript).readText())
    }

    @Test
    fun authenticatesBeforeWritingAnyFiles() {
        val source = files.newFolder()
        val target = files.newFolder()
        write(source, provider, "model = \"example\"")
        val archive = LocalBackup.encode(source, password)
        assertThrows(AEADBadTagException::class.java) {
            LocalBackup.restoreInto(target, archive, "wrong password".toCharArray()) { _, _ -> error("unexpected write") }
        }
        archive[archive.lastIndex] = (archive.last().toInt() xor 1).toByte()
        assertThrows(AEADBadTagException::class.java) { restore(target, archive) }
        assertFalse(File(target, provider).exists())
    }

    @Test
    fun filtersConflictingChatAssignmentsWhenNoAssignmentFileExists() {
        val source = files.newFolder()
        val target = files.newFolder()
        write(source, transcript, """{"message":"backup chat"}""")
        write(source, "state/local-host/sessions/fresh.jsonl", """{"message":"new chat"}""")
        write(source, chatSelections, """
            {"sessions":{"chat":"backup-uia","fresh":"fresh-uia"},
             "models":{"chat":"provider/old","fresh":"provider/new"},
             "projects":{"project":"project-uia"},"caption_chats":["chat","fresh"],
             "uia_models":{"backup-uia":{"model":"provider/uia","effort":"high"}}}
        """.trimIndent())
        write(target, transcript, """{"message":"different local chat"}""")

        restore(target, LocalBackup.encode(source, password))

        val restored = JsonParser.parseString(File(target, chatSelections).readText()).asJsonObject
        assertEquals("""{"message":"different local chat"}""", File(target, transcript).readText())
        assertFalse(restored.getAsJsonObject("sessions").has("chat"))
        assertFalse(restored.getAsJsonObject("models").has("chat"))
        assertEquals("fresh-uia", restored.getAsJsonObject("sessions").get("fresh").asString)
        assertEquals("provider/new", restored.getAsJsonObject("models").get("fresh").asString)
        assertEquals("project-uia", restored.getAsJsonObject("projects").get("project").asString)
        assertEquals(listOf("fresh"), restored.getAsJsonArray("caption_chats").map { it.asString })
        val uiaModel = restored.getAsJsonObject("uia_models").getAsJsonObject("backup-uia")
        assertEquals("provider/uia", uiaModel.get("model").asString)
        assertEquals("high", uiaModel.get("effort").asString)
    }

    @Test
    fun freshRestorePublishesVerifiedOriginalAndManifestBeforeChat() {
        val source = files.newFolder()
        val target = files.newFolder()
        val original = byteArrayOf(0, -1, 0x50, 0x4b, 9, -128, 42, 0)
        val manifest = attach(source, original)
        write(source, provider, """model = "example" """)
        write(source, "$attachmentDirectory/lock", "transient")
        write(source, "$attachmentDirectory/${"c".repeat(64)}.data", "unreferenced upload")
        write(source, "state/fleet-role-v1/private.key", "fleet secret")
        write(source, "state/uia-room-vault/room.json", "vault secret")
        write(source, "profiles/default/providers/private.key", "provider secret")
        write(source, "identity/signing.key", "signing secret")
        val published = mutableListOf<String>()

        assertEquals(5, LocalBackup.restoreInto(target, LocalBackup.encode(source, password), password) { file, content ->
            published += file.relativeTo(target).invariantSeparatorsPath
            file.writeBytes(content)
        })

        assertEquals(listOf(originalPath, manifestPath), published.take(2))
        assertEquals(hostedRecord, published.last())
        assertArrayEquals(original, File(target, originalPath).readBytes())
        assertEquals(manifest, File(target, manifestPath).readText())
        assertEquals(File(source, transcript).readText(), File(target, transcript).readText())
        assertEquals(setOf(PosixFilePermission.OWNER_READ, PosixFilePermission.OWNER_WRITE),
            Files.getPosixFilePermissions(File(target, originalPath).toPath()))
        assertFalse(File(target, "$attachmentDirectory/lock").exists())
        assertFalse(File(target, "$attachmentDirectory/${"c".repeat(64)}.data").exists())
        assertFalse(File(target, "state/fleet-role-v1/private.key").exists())
        assertFalse(File(target, "state/uia-room-vault/room.json").exists())
        assertFalse(File(target, "profiles/default/providers/private.key").exists())
        assertFalse(File(target, "identity/signing.key").exists())
        assertEquals(1, restore(target, LocalBackup.encode(source, password)))
    }

    @Test
    fun oldArchivesRestoreOrdinaryChatsButRejectMissingReferencedOriginals() {
        val source = files.newFolder()
        val target = files.newFolder()
        attach(source, byteArrayOf(1, 2, 3))
        val legacyComplete = encryptedZip(
            provider to """model = "example" """.encodeToByteArray(),
            transcript to """{"message":"before originals were supported"}""".encodeToByteArray(),
        )
        assertEquals(2, restore(target, legacyComplete))
        val fresh = files.newFolder()
        val legacyIncomplete = encryptedZip(
            provider to """model = "example" """.encodeToByteArray(),
            transcript to File(source, transcript).readBytes(),
        )
        val failure = assertThrows(LocalBackupFailure::class.java) {
            LocalBackup.restoreInto(fresh, legacyIncomplete, password) { _, _ -> error("unexpected write") }
        }
        assertEquals(LocalBackupIssue.MissingOriginal, failure.issue)
        assertFalse(File(fresh, transcript).exists())
    }

    @Test
    fun mismatchedOriginalIsRejectedBeforeWritesAndDivergentHistoryRemainsIndependent() {
        val source = files.newFolder()
        val target = files.newFolder()
        attach(source, byteArrayOf(1, 2, 3))
        val backup = LocalBackup.encode(source, password)
        write(target, originalPath, "collision")
        val conflict = assertThrows(LocalBackupFailure::class.java) {
            LocalBackup.restoreInto(target, backup, password) { _, _ -> error("unexpected write") }
        }
        assertEquals(LocalBackupIssue.OriginalConflict, conflict.issue)
        assertEquals("collision", File(target, originalPath).readText())

        write(target, transcript, """{"message":"different local chat"}""")
        assertEquals(0, restore(target, backup))
        assertEquals("collision", File(target, originalPath).readText())

        File(source, originalPath).writeBytes(byteArrayOf(3, 2, 1))
        val corrupt = assertThrows(LocalBackupFailure::class.java) { LocalBackup.encode(source, password) }
        assertEquals(LocalBackupIssue.MissingOriginal, corrupt.issue)
    }

    @Test
    fun rejectsOversizeOriginalArchiveAndAssignmentWithoutWriting() {
        val source = files.newFolder()
        val target = files.newFolder()
        val archiveLimit = 32 * 1024 * 1024
        attach(source, byteArrayOf(1), declaredSize = archiveLimit.toLong() + 1)
        RandomAccessFile(File(source, originalPath), "rw").use { it.setLength(archiveLimit.toLong() + 1) }
        val exportFailure = assertThrows(LocalBackupFailure::class.java) { LocalBackup.encode(source, password) }
        assertEquals(LocalBackupIssue.SizeLimit, exportFailure.issue)
        val bomb = encryptedZip(transcript to ByteArray(archiveLimit + 1))
        assertEquals(LocalBackupIssue.SizeLimit, assertThrows(LocalBackupFailure::class.java) {
            LocalBackup.restoreInto(target, bomb, password) { _, _ -> error("unexpected write") }
        }.issue)
        val assignments = encryptedZip(chatSelections to ByteArray(8 * 1024 * 1024 + 1))
        assertEquals(LocalBackupIssue.SizeLimit, assertThrows(LocalBackupFailure::class.java) {
            LocalBackup.restoreInto(target, assignments, password) { _, _ -> error("unexpected write") }
        }.issue)
    }

    @Test
    fun rejectsForeignArchivePathsAndSymlinkAncestorsBeforeWriting() {
        val target = files.newFolder()
        val valid = "route".encodeToByteArray()
        val traversal = encryptedZip(provider to valid, "profiles/default/../escape" to valid)
        assertThrows(IllegalArgumentException::class.java) {
            LocalBackup.restoreInto(target, traversal, password) { _, _ -> error("unexpected write") }
        }
        val elsewhere = files.newFolder()
        File(target, "profiles").mkdirs()
        Files.createSymbolicLink(File(target, "profiles/default").toPath(), elsewhere.toPath())
        val validArchive = encryptedZip(provider to valid)
        assertThrows(IllegalArgumentException::class.java) {
            LocalBackup.restoreInto(target, validArchive, password) { _, _ -> error("unexpected write") }
        }
        assertFalse(File(elsewhere, "providers/provider.toml").exists())
    }

    @Test
    fun rejectsTruncatedZipAndUnreferencedAttachmentEntries() {
        val target = files.newFolder()
        val raw = zipped(provider to byteArrayOf(8))
        val truncated = encrypt(raw.copyOf(raw.size - 1))
        assertThrows(IllegalArgumentException::class.java) {
            LocalBackup.restoreInto(target, truncated, password) { _, _ -> error("unexpected write") }
        }
        val names = raw.toString(Charsets.ISO_8859_1)
        val centralName = names.lastIndexOf(provider)
        check(centralName > names.indexOf(provider))
        val mismatchedDirectory = names.replaceRange(centralName, centralName + provider.length, "x".repeat(provider.length))
        assertThrows(IllegalArgumentException::class.java) {
            LocalBackup.restoreInto(target, encrypt(mismatchedDirectory.toByteArray(Charsets.ISO_8859_1)), password) {
                _, _ -> error("unexpected write")
            }
        }
        val unknown = encryptedZip(provider to byteArrayOf(1), originalPath to byteArrayOf(2))
        assertThrows(IllegalArgumentException::class.java) {
            LocalBackup.restoreInto(target, unknown, password) { _, _ -> error("unexpected write") }
        }
    }

    @Test
    fun rejectsDuplicateZipNamesAndForeignManifestScopeBeforeWriting() {
        val target = files.newFolder()
        val alternate = "profiles/default/providers/provideq.toml"
        val duplicate = zipped(provider to byteArrayOf(21), alternate to byteArrayOf(22))
            .toString(Charsets.ISO_8859_1).replace(alternate, provider).toByteArray(Charsets.ISO_8859_1)
        assertThrows(IllegalArgumentException::class.java) {
            LocalBackup.restoreInto(target, encrypt(duplicate), password) { _, _ -> error("unexpected write") }
        }

        val source = files.newFolder()
        val manifest = attach(source, byteArrayOf(1, 2, 3))
        val attachmentEntries = arrayOf(
            transcript to File(source, transcript).readBytes(),
            originalPath to File(source, originalPath).readBytes(),
        )
        val mismatchedSession = encryptedZip(
            *attachmentEntries,
            hostedRecord to File(source, hostedRecord).readBytes(),
            manifestPath to manifest.replace(""""session":"chat"""", """"session":"foreign"""").encodeToByteArray(),
        )
        assertEquals(LocalBackupIssue.MissingOriginal, assertThrows(LocalBackupFailure::class.java) {
            LocalBackup.restoreInto(target, mismatchedSession, password) { _, _ -> error("unexpected write") }
        }.issue)
        val duplicateManifest = encryptedZip(
            *attachmentEntries,
            hostedRecord to File(source, hostedRecord).readBytes(),
            manifestPath to manifest.replace(""""ready":true""", """"ready":false,"ready":true""").encodeToByteArray(),
        )
        assertEquals(LocalBackupIssue.MissingOriginal, assertThrows(LocalBackupFailure::class.java) {
            LocalBackup.restoreInto(target, duplicateManifest, password) { _, _ -> error("unexpected write") }
        }.issue)
        val foreignTenant = encryptedZip(
            *attachmentEntries,
            hostedRecord to """{"session_id":"chat","tenant":"other"}""".encodeToByteArray(),
            manifestPath to manifest.encodeToByteArray(),
        )
        assertEquals(LocalBackupIssue.MissingOriginal, assertThrows(LocalBackupFailure::class.java) {
            LocalBackup.restoreInto(target, foreignTenant, password) { _, _ -> error("unexpected write") }
        }.issue)
    }

    @Test
    fun retriesPublicationAfterInterruptedHostedRecordWithoutReplacingOriginals() {
        val source = files.newFolder()
        val target = files.newFolder()
        val original = byteArrayOf(12, -48, 0)
        val manifest = attach(source, original)
        write(source, chatSelections, """{"sessions":{"chat":"uia-example"}}""")
        val backup = LocalBackup.encode(source, password)
        assertThrows(IOException::class.java) {
            LocalBackup.restoreInto(target, backup, password) { file, bytes ->
                if (file.relativeTo(target).invariantSeparatorsPath == hostedRecord) throw IOException("simulated write failure")
                file.writeBytes(bytes)
            }
        }
        assertArrayEquals(original, File(target, originalPath).readBytes())
        assertEquals(manifest, File(target, manifestPath).readText())
        assertFalse(File(target, chatSelections).exists())
        val retried = mutableListOf<String>()
        assertEquals(2, LocalBackup.restoreInto(target, backup, password) { file, bytes ->
            retried += file.relativeTo(target).invariantSeparatorsPath
            file.writeBytes(bytes)
        })
        assertEquals(listOf(hostedRecord, chatSelections), retried)
        assertArrayEquals(original, File(target, originalPath).readBytes())
    }

    private val attachmentDirectory =
        "state/local-host/host/hosted-sessions/session-files-v1/f4b0215879098e5895b07970d51ba61396ac668511d23930a9d7ee4202394a13"
    private val fileId = "a".repeat(64)
    private val originalPath = "$attachmentDirectory/$fileId.data"
    private val manifestPath = "$attachmentDirectory/$fileId.json"

    private fun attach(root: File, original: ByteArray, declaredSize: Long = original.size.toLong()): String {
        val digest = MessageDigest.getInstance("SHA-256").digest(original).joinToString("") { "%02x".format(it) }
        val reference = """{"file_id":"$fileId","name":"original.bin","mime":"application/octet-stream","size_bytes":$declaredSize,"sha256":"$digest"}"""
        val record = """{"session_id":"chat","thread":"chat-thread","sequence":0,"recorded_at":"2026-01-01T00:00:00Z","kind":"item","payload":{"type":"user_message","id":"message","content":[],"files":[$reference]}}"""
        val manifest = """{"session":"chat","file":$reference,"ready":true,"submitted":true,"excerpt":null}"""
        write(root, transcript, "$record\n")
        write(root, hostedRecord, """{"session_id":"chat","tenant":null}""")
        write(root, manifestPath, manifest)
        File(root, originalPath).writeBytes(original)
        return manifest
    }

    private fun encryptedZip(vararg contents: Pair<String, ByteArray>): ByteArray = encrypt(zipped(*contents))

    private fun zipped(vararg contents: Pair<String, ByteArray>): ByteArray {
        val archive = ByteArrayOutputStream()
        ZipOutputStream(archive).use { zip ->
            for ((name, value) in contents) {
                zip.putNextEntry(ZipEntry(name))
                zip.write(value)
                zip.closeEntry()
            }
        }
        return archive.toByteArray()
    }

    // The historical encrypted HARWBK01 envelope. These fixtures don't use the exporter.
    private fun encrypt(zip: ByteArray): ByteArray {
        val salt = ByteArray(16) { (it + 1).toByte() }
        val nonce = ByteArray(12) { (it + 17).toByte() }
        val header = "HARWBK01".encodeToByteArray() + salt + nonce
        val key = SecretKeyFactory.getInstance("PBKDF2WithHmacSHA256")
            .generateSecret(PBEKeySpec(password, salt, 600_000, 256)).encoded
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.ENCRYPT_MODE, SecretKeySpec(key, "AES"), GCMParameterSpec(128, nonce))
        cipher.updateAAD(header)
        return header + cipher.doFinal(zip)
    }

    private fun restore(root: File, bytes: ByteArray): Int =
        LocalBackup.restoreInto(root, bytes, password) { target, content -> target.writeBytes(content) }

    private fun write(root: File, path: String, content: String) {
        File(root, path).apply {
            parentFile!!.mkdirs()
            writeText(content)
        }
    }
}
