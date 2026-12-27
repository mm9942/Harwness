package dev.harw.mobile

import android.content.Context
import android.net.Uri
import android.util.AtomicFile
import com.google.gson.JsonArray
import com.google.gson.JsonObject
import com.google.gson.JsonParser
import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.InputStream
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.nio.file.StandardOpenOption.READ
import java.nio.file.attribute.PosixFilePermission
import java.nio.file.Files
import java.nio.file.LinkOption.NOFOLLOW_LINKS
import java.security.SecureRandom
import java.util.zip.ZipEntry
import java.util.zip.ZipInputStream
import java.util.zip.ZipOutputStream
import javax.crypto.Cipher
import javax.crypto.SecretKeyFactory
import javax.crypto.spec.GCMParameterSpec
import javax.crypto.spec.PBEKeySpec
import javax.crypto.spec.SecretKeySpec

internal enum class LocalBackupIssue { SizeLimit, MissingOriginal, OriginalConflict }

internal class LocalBackupFailure(val issue: LocalBackupIssue) : IllegalArgumentException(issue.name)

internal object LocalBackup {
    private val magic = "HARWBK01".toByteArray(Charsets.US_ASCII)
    private const val saltSize = 16
    private const val nonceSize = 12
    private const val limit = 32 * 1024 * 1024
    private const val maxEntries = 8192
    private const val chatTranscripts = "state/local-host/sessions"
    private const val hostedRecords = "state/local-host/host/hosted-sessions"
    private val paths = listOf(
        "profiles/default" to Regex("config[.]toml|chat-uias[.]json"),
        "profiles/default/providers" to Regex("[a-z0-9][a-z0-9_-]{0,63}\\.toml"),
        "models" to Regex("[a-z0-9][a-z0-9_-]{0,63}--[A-Za-z0-9._-]{1,248}\\.toml"),
        chatTranscripts to Regex("[A-Za-z0-9_-]{1,128}\\.(jsonl|meta\\.json)"),
        hostedRecords to Regex("[A-Za-z0-9_-]{1,128}[.]json"),
    )
    private const val chatSelections = "profiles/default/chat-uias.json"
    // Keep merged assignments within the Rust reader's MAX_ASSIGNMENT_BYTES.
    private const val chatSelectionLimit = 8 * 1024 * 1024

    private const val agents = "profiles/default/agents"
    private val uiaDirectory = Regex("(phone-uia|uia-[a-z0-9_-]{1,128})")
    private val uiaFile = Regex("definition[.]toml|system[.]md")

    private fun accepted(directory: String, name: String): Boolean =
        paths.any { (dir, pattern) -> dir == directory && pattern.matches(name) } ||
            LocalBackupAttachments.accepts(directory, name) ||
            (directory.substringBeforeLast('/') == agents &&
                uiaDirectory.matches(directory.substringAfterLast('/')) && uiaFile.matches(name))

    @Synchronized
    fun export(context: Context, uri: Uri, password: CharArray) {
        val encrypted = encode(File(context.filesDir, "harw-home"), password)
        checkNotNull(context.contentResolver.openOutputStream(uri, "wt")).use { it.write(encrypted) }
    }

    internal fun encode(root: File, password: CharArray): ByteArray {
        require(password.size >= 12)
        val archive = ByteArrayOutputStream()
        val budget = BackupBudget()
        val references = linkedMapOf<String, LocalBackupAttachments.Reference>()
        val verifiedSessions = mutableSetOf<String>()
        ZipOutputStream(archive).use { zip ->
            val uias = checkedPath(root, agents, directory = true).listFiles().orEmpty()
                .filter { uiaDirectory.matches(it.name) && Files.isDirectory(it.toPath(), NOFOLLOW_LINKS) }
                .map { "$agents/${it.name}" to uiaFile }
            for ((directory, pattern) in paths + uias) {
                val source = checkedPath(root, directory, directory = true)
                val attachmentSessions = if (directory == hostedRecords) {
                    references.values.mapTo(mutableSetOf()) { it.session }
                } else emptySet()
                for (file in source.listFiles().orEmpty().sortedBy { it.name }) {
                    if (!pattern.matches(file.name)) continue
                    val name = "$directory/${file.name}"
                    val checked = checkedPath(root, name)
                    val value = open(checked).use { budget.read(it, entryLimit(name)) }
                    try {
                        LocalBackupAttachments.collect(name, value, references)
                        val session = chatId(name)
                        if (session in attachmentSessions) {
                            LocalBackupAttachments.verifySession(value, session)
                            verifiedSessions.add(session)
                        }
                        zip.writeEntry(name, value)
                    } finally {
                        value.fill(0)
                    }
                }
            }
            for (file in references.values) {
                if (file.session !in verifiedSessions) throw LocalBackupFailure(LocalBackupIssue.MissingOriginal)
                val manifest = readOriginal(root, file.manifestPath, budget)
                try {
                    LocalBackupAttachments.verifyManifest(manifest, file)
                    zip.writeEntry(file.manifestPath, manifest)
                } finally {
                    manifest.fill(0)
                }
                checkSize(file.size <= budget.remaining)
                val original = readOriginal(root, file.dataPath, budget)
                try {
                    LocalBackupAttachments.verifyData(original, file)
                    zip.writeEntry(file.dataPath, original)
                } finally {
                    original.fill(0)
                }
            }
        }
        checkSize(archive.size() <= limit)
        val header = magic + ByteArray(saltSize + nonceSize).apply { SecureRandom().nextBytes(this) }
        val plaintext = archive.toByteArray()
        try {
            return header + cipher(Cipher.ENCRYPT_MODE, password, header).doFinal(plaintext)
        } finally {
            plaintext.fill(0)
        }
    }

    @Synchronized
    fun restore(context: Context, uri: Uri, password: CharArray): Int {
        val headerSize = magic.size + saltSize + nonceSize
        val bytes = checkNotNull(context.contentResolver.openInputStream(uri)).use {
            readBounded(it, limit + headerSize + 16)
        }
        return restoreInto(File(context.filesDir, "harw-home"), bytes, password, ::writeAtomically)
    }

    internal fun restoreInto(root: File, bytes: ByteArray, password: CharArray, write: (File, ByteArray) -> Unit): Int {
        val headerSize = magic.size + saltSize + nonceSize
        require(bytes.size in (headerSize + 16)..(limit + headerSize + 16))
        require(bytes.copyOfRange(0, magic.size).contentEquals(magic))
        val header = bytes.copyOfRange(0, headerSize)
        val decoded = cipher(Cipher.DECRYPT_MODE, password, header).doFinal(bytes, headerSize, bytes.size - headerSize)
        val entries = linkedMapOf<String, ByteArray>()
        try {
            val directoryNames = zipDirectoryNames(decoded)
            val budget = BackupBudget()
            ZipInputStream(ByteArrayInputStream(decoded)).use { zip ->
                while (true) {
                    val entry = zip.nextEntry ?: break
                    val directory = entry.name.substringBeforeLast('/', "")
                    val name = entry.name.substringAfterLast('/')
                    require(!entry.isDirectory && accepted(directory, name))
                    require(entry.name !in entries)
                    entries[entry.name] = budget.read(zip, entryLimit(entry.name))
                }
            }
            require(entries.keys.toList() == directoryNames)
            val targets = entries.keys.associateWith { checkedPath(root, it) }
            val conflicts = entries.filterKeys(::isChatState).mapNotNull { (name, value) ->
                val target = targets.getValue(name)
                if (target.exists() && !matches(target, value)) chatId(name) else null
            }.toSet()
            val skipAttachments = validateAttachments(entries, targets, conflicts)
            entries[chatSelections]?.let { incoming ->
                val currentSelections = targets.getValue(chatSelections)
                if (currentSelections.exists() || conflicts.isNotEmpty()) {
                    val current = if (currentSelections.exists()) {
                        open(currentSelections).use { readBounded(it, chatSelectionLimit) }
                    } else "{}".encodeToByteArray()
                    try {
                        entries[chatSelections] = mergeChatSelections(current, incoming, conflicts)
                        incoming.fill(0)
                    } finally {
                        current.fill(0)
                    }
                }
            }
            var restored = 0
            // Publish original bytes and then the manifest before a transcript can reference them.
            // Publish the hosted record after its transcript and metadata.
            for ((name, value) in entries.entries.sortedBy { publishOrder(it.key) }) {
                if (name in skipAttachments) continue
                val target = checkedPath(root, name)
                val chatState = isChatState(name)
                val attachment = LocalBackupAttachments.isEntry(name)
                if (chatState && (chatId(name) in conflicts || target.exists())) continue
                if (attachment && target.exists()) {
                    checkOriginalTarget(target, value)
                    continue
                }
                check(target.parentFile!!.isDirectory || target.parentFile!!.mkdirs())
                write(target, value)
                if (attachment) {
                    Files.setPosixFilePermissions(target.toPath(), privateFilePermissions)
                }
                restored++
            }
            return restored
        } finally {
            decoded.fill(0)
            entries.values.forEach { it.fill(0) }
        }
    }

    private val privateFilePermissions = setOf(PosixFilePermission.OWNER_READ, PosixFilePermission.OWNER_WRITE)

    private fun isChatState(name: String): Boolean {
        val directory = name.substringBeforeLast('/')
        return directory == chatTranscripts || directory == hostedRecords
    }

    private fun publishOrder(name: String): Int = when {
        LocalBackupAttachments.isEntry(name) && name.endsWith(".data") -> 0
        LocalBackupAttachments.isEntry(name) -> 1
        name == chatSelections -> 4
        name.substringBeforeLast('/') == hostedRecords -> 3
        else -> 2
    }

    private fun entryLimit(name: String): Int = when {
        name == chatSelections -> chatSelectionLimit
        LocalBackupAttachments.isEntry(name) && name.endsWith(".json") -> LocalBackupAttachments.manifestLimit
        else -> limit
    }

    private fun readOriginal(root: File, name: String, budget: BackupBudget): ByteArray {
        val file = checkedPath(root, name)
        if (!file.exists()) throw LocalBackupFailure(LocalBackupIssue.MissingOriginal)
        return open(file).use { budget.read(it, entryLimit(name)) }
    }

    private fun validateAttachments(
        entries: Map<String, ByteArray>,
        targets: Map<String, File>,
        conflicts: Set<String>,
    ): Set<String> {
        val references = linkedMapOf<String, LocalBackupAttachments.Reference>()
        entries.forEach { (name, bytes) -> LocalBackupAttachments.collect(name, bytes, references) }
        val paths = references.values.flatMapTo(mutableSetOf()) { listOf(it.dataPath, it.manifestPath) }
        require(entries.keys.none { LocalBackupAttachments.isEntry(it) && it !in paths })

        val discarded = mutableSetOf<String>()
        val checkedSessions = mutableSetOf<String>()
        for (reference in references.values) {
            if (reference.session in conflicts) {
                discarded.add(reference.dataPath)
                discarded.add(reference.manifestPath)
                continue
            }
            if (checkedSessions.add(reference.session)) {
                val record = entries["$hostedRecords/${reference.session}.json"]
                    ?: throw LocalBackupFailure(LocalBackupIssue.MissingOriginal)
                LocalBackupAttachments.verifySession(record, reference.session)
            }
            val manifest = entries[reference.manifestPath] ?: throw LocalBackupFailure(LocalBackupIssue.MissingOriginal)
            val original = entries[reference.dataPath] ?: throw LocalBackupFailure(LocalBackupIssue.MissingOriginal)
            LocalBackupAttachments.verifyManifest(manifest, reference)
            LocalBackupAttachments.verifyData(original, reference)
            checkOriginalTarget(targets.getValue(reference.manifestPath), manifest)
            checkOriginalTarget(targets.getValue(reference.dataPath), original)
        }
        return discarded
    }

    private fun checkOriginalTarget(target: File, bytes: ByteArray) {
        if (target.exists() &&
            (!matches(target, bytes) || Files.getPosixFilePermissions(target.toPath(), NOFOLLOW_LINKS)
                .any { it !in privateFilePermissions })
        ) {
            throw LocalBackupFailure(LocalBackupIssue.OriginalConflict)
        }
    }

    private fun checkedPath(root: File, name: String, directory: Boolean = false): File {
        var current = root.toPath()
        val components = name.split('/')
        require(Files.notExists(current, NOFOLLOW_LINKS) || Files.isDirectory(current, NOFOLLOW_LINKS))
        for ((index, component) in components.withIndex()) {
            require(component.isNotEmpty() && component != "." && component != ".." && '\\' !in component)
            current = current.resolve(component)
            if (Files.notExists(current, NOFOLLOW_LINKS)) continue
            val isDirectory = directory || index < components.lastIndex
            require(if (isDirectory) Files.isDirectory(current, NOFOLLOW_LINKS) else Files.isRegularFile(current, NOFOLLOW_LINKS))
        }
        return current.toFile()
    }

    private fun open(file: File): InputStream = Files.newInputStream(file.toPath(), READ, NOFOLLOW_LINKS)

    /**
     * Check the single-disk central directory, then require the streaming
     * reader to see these same entries before attempting publication.
     */
    private fun zipDirectoryNames(archive: ByteArray): List<String> {
        val end = archive.size - 22
        require(end >= 0)
        val view = ByteBuffer.wrap(archive).order(ByteOrder.LITTLE_ENDIAN)
        view.position(end)
        require(view.int == 0x06054b50 && view.short.toInt() == 0 && view.short.toInt() == 0)
        val localCount = view.short.toInt() and 0xffff
        val totalCount = view.short.toInt() and 0xffff
        val directorySize = view.int
        val directoryStart = view.int
        require(view.short.toInt() == 0 && localCount == totalCount && totalCount <= maxEntries)
        require(directoryStart in 0..end && directorySize == end - directoryStart)
        if (totalCount == 0) {
            require(end == 0)
            return emptyList()
        }
        require(directoryStart >= 30 && view.getInt(0) == 0x04034b50)
        var position = directoryStart
        val names = List(totalCount) {
            require(position <= end - 46 && view.getInt(position) == 0x02014b50)
            val nameSize = view.getShort(position + 28).toInt() and 0xffff
            val extraSize = view.getShort(position + 30).toInt() and 0xffff
            val commentSize = view.getShort(position + 32).toInt() and 0xffff
            val localOffset = view.getInt(position + 42)
            require(view.getShort(position + 34).toInt() == 0)
            require(localOffset in 0..(directoryStart - 30) && view.getInt(localOffset) == 0x04034b50)
            val start = position + 46
            position = start + nameSize + extraSize + commentSize
            require(nameSize > 0 && position <= end)
            archive.decodeToString(start, start + nameSize, throwOnInvalidSequence = true)
        }
        require(position == end)
        return names
    }

    private fun ZipOutputStream.writeEntry(name: String, value: ByteArray) {
        putNextEntry(ZipEntry(name))
        write(value)
        closeEntry()
    }

    private class BackupBudget {
        var remaining = limit
            private set
        private var entries = 0

        fun read(input: InputStream, entryLimit: Int): ByteArray {
            checkSize(entries < maxEntries)
            return readBounded(input, minOf(remaining, entryLimit)).also {
                remaining -= it.size
                entries++
            }
        }
    }

    private fun checkSize(accepted: Boolean) {
        if (!accepted) throw LocalBackupFailure(LocalBackupIssue.SizeLimit)
    }

    private fun chatId(name: String): String =
        name.substringAfterLast('/').removeSuffix(".meta.json").removeSuffix(".jsonl").removeSuffix(".json")

    private fun mergeChatSelections(current: ByteArray, incoming: ByteArray, conflicts: Set<String>): ByteArray {
        val merged = JsonParser.parseString(current.decodeToString(throwOnInvalidSequence = true)).asJsonObject
        val saved = JsonParser.parseString(incoming.decodeToString(throwOnInvalidSequence = true)).asJsonObject
        for (field in listOf("sessions", "models", "projects", "uia_models")) {
            val additions = saved.getAsJsonObject(field) ?: continue
            val target = merged.getAsJsonObject(field) ?: JsonObject().also { merged.add(field, it) }
            for ((key, value) in additions.entrySet()) {
                // Projects and UIA models are not keyed by chat id.
                if (!target.has(key) && (field == "projects" || field == "uia_models" || key !in conflicts)) target.add(key, value)
            }
        }
        // The absence of a profile means memory is enabled. For the same chat,
        // never replace an existing opt-out (or an unknown future value) with
        // that default; an incoming opt-out also wins over an explicit default.
        // Conflicting histories are different chats and retain local settings.
        saved.getAsJsonObject("profiles")?.let { additions ->
            val target = merged.getAsJsonObject("profiles") ?: JsonObject().also { merged.add("profiles", it) }
            for ((id, value) in additions.entrySet()) {
                if (id in conflicts) continue
                val old = target.get(id)
                val wasDefault = old?.isJsonPrimitive == true && old.asJsonPrimitive.isString &&
                    old.asString == "local_independent"
                if (old == null || wasDefault) target.add(id, value)
            }
        }
        saved.getAsJsonArray("caption_chats")?.let { additions ->
            val target = merged.getAsJsonArray("caption_chats") ?: JsonArray().also { merged.add("caption_chats", it) }
            val known = target.mapTo(mutableSetOf()) { it.asString }
            for (entry in additions) {
                val id = entry.asString
                if (id !in conflicts && known.add(id)) target.add(id)
            }
        }
        return merged.toString().encodeToByteArray().also { checkSize(it.size <= chatSelectionLimit) }
    }

    private fun matches(target: File, value: ByteArray): Boolean {
        if (!Files.isRegularFile(target.toPath(), NOFOLLOW_LINKS) || target.length() != value.size.toLong()) return false
        val buffer = ByteArray(8192)
        return try {
            open(target).use { input ->
                var offset = 0
                while (offset < value.size) {
                    val count = input.read(buffer, 0, minOf(buffer.size, value.size - offset))
                    if (count < 0 || (0 until count).any { buffer[it] != value[offset + it] }) return false
                    offset += count
                }
                input.read() == -1
            }
        } finally {
            buffer.fill(0)
        }
    }

    private fun writeAtomically(target: File, value: ByteArray) {
        val file = AtomicFile(target)
        val output = file.startWrite()
        try {
            output.write(value)
            output.fd.sync()
            file.finishWrite(output)
        } catch (error: Exception) {
            file.failWrite(output)
            throw error
        }
    }

    private fun cipher(mode: Int, password: CharArray, header: ByteArray): Cipher {
        val salt = header.copyOfRange(magic.size, magic.size + saltSize)
        val spec = PBEKeySpec(password, salt, 600_000, 256)
        val key = try {
            SecretKeyFactory.getInstance("PBKDF2WithHmacSHA256").generateSecret(spec).encoded
        } finally {
            spec.clearPassword()
        }
        return try {
            Cipher.getInstance("AES/GCM/NoPadding").apply {
                init(mode, SecretKeySpec(key, "AES"), GCMParameterSpec(128, header.takeLast(nonceSize).toByteArray()))
                updateAAD(header)
            }
        } finally {
            key.fill(0)
        }
    }

    private fun readBounded(input: InputStream, max: Int): ByteArray {
        val output = ByteArrayOutputStream()
        val buffer = ByteArray(8192)
        while (true) {
            val count = input.read(buffer)
            if (count < 0) return output.toByteArray()
            checkSize(count <= max - output.size())
            output.write(buffer, 0, count)
        }
    }
}
