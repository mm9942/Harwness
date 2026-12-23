package dev.harw.mobile

import com.google.gson.JsonObject
import com.google.gson.JsonParser
import com.google.gson.Strictness
import com.google.gson.stream.JsonReader
import com.google.gson.stream.JsonToken
import java.io.InputStreamReader
import java.io.StringReader
import java.security.MessageDigest

internal object LocalBackupAttachments {
    private const val transcripts = "state/local-host/sessions/"
    // The local owner has no tenant. This is the v1 SessionHost namespace for
    // BLAKE3 derive_key("harw session files tenant v1", [0]).
    private const val directory = "state/local-host/host/hosted-sessions/session-files-v1/" +
        "f4b0215879098e5895b07970d51ba61396ac668511d23930a9d7ee4202394a13"
    private const val maxAttachments = 4096
    private const val maxMessageAttachments = 16
    private const val maxFileBytes = 256L * 1024 * 1024
    const val manifestLimit = 32 * 1024
    private val digestPattern = Regex("[0-9a-f]{64}")
    private val entryPattern = Regex("[0-9a-f]{64}\\.(data|json)")
    private val referenceFields = setOf("file_id", "name", "mime", "size_bytes", "sha256")
    private val manifestFields = setOf("session", "file", "ready", "submitted", "excerpt")

    data class Reference(
        val session: String,
        val id: String,
        val name: String,
        val mime: String,
        val size: Long,
        val sha256: String,
    ) {
        val dataPath: String get() = "$directory/$id.data"
        val manifestPath: String get() = "$directory/$id.json"
    }

    fun accepts(directoryName: String, fileName: String): Boolean =
        directoryName == directory && entryPattern.matches(fileName)

    fun isEntry(path: String): Boolean =
        accepts(path.substringBeforeLast('/', ""), path.substringAfterLast('/'))

    fun collect(path: String, bytes: ByteArray, references: MutableMap<String, Reference>) {
        if (!path.startsWith(transcripts) || !path.endsWith(".jsonl")) return
        val session = path.removePrefix(transcripts).removeSuffix(".jsonl")
        InputStreamReader(bytes.inputStream(), Charsets.UTF_8.newDecoder()).buffered().useLines { lines ->
            for (line in lines) {
                val record = parseObject(line.trimStart().removePrefix("\uFEFF")) ?: continue
                if (record.string("kind") != "item") continue
                val message = record.get("payload")?.takeIf { it.isJsonObject }?.asJsonObject ?: continue
                if (message.string("type") != "user_message") continue
                val files = message.get("files") ?: continue
                if (!files.isJsonArray || files.asJsonArray.size() > maxMessageAttachments ||
                    record.string("session_id") != session
                ) {
                    throw LocalBackupFailure(LocalBackupIssue.MissingOriginal)
                }
                for (raw in files.asJsonArray) {
                    val reference = raw.takeIf { it.isJsonObject }?.asJsonObject?.let { reference(session, it) }
                        ?: throw LocalBackupFailure(LocalBackupIssue.MissingOriginal)
                    val existing = references.putIfAbsent(reference.id, reference)
                    if (existing != null && existing != reference) throw LocalBackupFailure(LocalBackupIssue.MissingOriginal)
                    if (references.size > maxAttachments) throw LocalBackupFailure(LocalBackupIssue.SizeLimit)
                }
            }
        }
    }

    fun verifySession(bytes: ByteArray, expected: String) {
        val record = parseStoredObject(bytes)
        val tenant = record?.get("tenant")
        if (record?.string("session_id") != expected || (tenant != null && !tenant.isJsonNull)) {
            throw LocalBackupFailure(LocalBackupIssue.MissingOriginal)
        }
    }

    fun verifyManifest(bytes: ByteArray, expected: Reference) {
        val manifest = parseStoredObject(bytes)
        val file = manifest?.get("file")?.takeIf { it.isJsonObject }?.asJsonObject
        val excerpt = manifest?.get("excerpt")
        if (bytes.size > manifestLimit || manifest == null || file == null ||
            !manifestFields.containsAll(manifest.keySet()) ||
            manifest.string("session") != expected.session ||
            !manifest.isTrue("ready") || !manifest.isTrue("submitted") ||
            (excerpt != null && !excerpt.isJsonNull && !(excerpt.isJsonPrimitive && excerpt.asJsonPrimitive.isString)) ||
            reference(expected.session, file) != expected
        ) {
            throw LocalBackupFailure(LocalBackupIssue.MissingOriginal)
        }
    }

    fun verifyData(bytes: ByteArray, expected: Reference) {
        if (bytes.size.toLong() != expected.size ||
            MessageDigest.getInstance("SHA-256").digest(bytes).joinToString("") { "%02x".format(it) } != expected.sha256
        ) {
            throw LocalBackupFailure(LocalBackupIssue.MissingOriginal)
        }
    }

    private fun reference(session: String, data: JsonObject): Reference? {
        if (data.keySet() != referenceFields) return null
        val id = data.string("file_id")?.takeIf(digestPattern::matches) ?: return null
        val digest = data.string("sha256")?.takeIf(digestPattern::matches) ?: return null
        val name = data.string("name")?.takeIf {
            it.isNotBlank() && it.encodeToByteArray().size <= 255 && it.none(Char::isISOControl)
        } ?: return null
        val mime = data.string("mime")?.takeIf {
            it.length <= 255 && it.isNotBlank() && it.all { ch -> ch in ' '..'~' }
        } ?: return null
        val size = data.get("size_bytes")?.takeIf { it.isJsonPrimitive && it.asJsonPrimitive.isNumber }
            ?.asString?.toLongOrNull()?.takeIf { it in 0..maxFileBytes } ?: return null
        return Reference(session, id, name, mime, size, digest)
    }

    private fun parseStoredObject(bytes: ByteArray): JsonObject? = try {
        val text = bytes.decodeToString(throwOnInvalidSequence = true)
        JsonReader(StringReader(text)).use { reader ->
            reader.strictness = Strictness.STRICT
            val record = readStoredObject(reader, checkFile = true)
            require(reader.peek() == JsonToken.END_DOCUMENT)
            record
        }
    } catch (_: Exception) {
        null
    }

    private fun readStoredObject(reader: JsonReader, checkFile: Boolean): JsonObject {
        val data = JsonObject()
        reader.beginObject()
        while (reader.hasNext()) {
            val name = reader.nextName()
            // The native manifest decoder rejects duplicate typed fields.
            require(!data.has(name))
            val field = if (checkFile && name == "file" && reader.peek() == JsonToken.BEGIN_OBJECT) {
                readStoredObject(reader, checkFile = false)
            } else JsonParser.parseReader(reader)
            data.add(name, field)
        }
        reader.endObject()
        return data
    }

    private fun parseObject(text: String): JsonObject? {
        // Keep accepting legacy transcript content that did not have typed items.
        if (!text.startsWith('{')) return null
        return JsonReader(StringReader(text)).use { reader ->
            reader.strictness = Strictness.STRICT
            val element = JsonParser.parseReader(reader)
            require(reader.peek() == JsonToken.END_DOCUMENT)
            element.asJsonObject
        }
    }

    private fun JsonObject.string(key: String): String? =
        get(key)?.takeIf { it.isJsonPrimitive && it.asJsonPrimitive.isString }?.asString

    private fun JsonObject.isTrue(key: String): Boolean =
        get(key)?.takeIf { it.isJsonPrimitive && it.asJsonPrimitive.isBoolean }?.asBoolean == true
}
