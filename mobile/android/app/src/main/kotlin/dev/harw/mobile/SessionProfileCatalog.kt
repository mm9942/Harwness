package dev.harw.mobile

import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import java.io.DataInputStream
import java.io.DataOutputStream
import java.io.IOException

internal data class FleetWorkerBinding(
    val fleet: String,
    val originNode: String,
    val originPin: String,
    val originOnion: String,
    val originGeneration: ULong,
    val node: String,
    val pin: String,
    val controlOnion: String,
) {
    init {
        require(originGeneration > 0uL)
        require(listOf(fleet, originNode, originPin, originOnion, node, pin, controlOnion).all { value ->
            value.length in 1..512 && value.none(Char::isISOControl)
        })
    }
}

internal data class SavedSessionProfile(val id: String, val document: String, val worker: FleetWorkerBinding? = null) {
    init {
        require(Regex("[a-zA-Z0-9-]{1,64}").matches(id))
        require(document.encodeToByteArray().size in 1..MaxDocument)
    }
}

internal data class SessionProfileVisit(val id: String, val epoch: Long)

/** One snapshot owns the remembered rows and active selector in the same AtomicFile. */
internal data class SessionProfileCatalog(
    val rows: List<SavedSessionProfile> = emptyList(),
    val activeId: String? = null,
) {
    val active: SavedSessionProfile? get() = rows.firstOrNull { it.id == activeId }

    init {
        require(rows.size <= MaxProfiles && rows.distinctBy { it.id }.size == rows.size)
        require(activeId == null || active != null)
    }

    fun remember(row: SavedSessionProfile): SessionProfileCatalog {
        val prior = rows.firstOrNull { it.id == row.id }
        check(prior == null || prior == row) { "A different profile already owns that selection." }
        if (prior != null) return this
        check(rows.size < MaxProfiles) { "Forget a saved session profile before adding another." }
        return copy(rows = rows + row)
    }

    fun select(expectedActive: String?, row: SavedSessionProfile): SessionProfileCatalog {
        requireExact(expectedActive, row)
        return copy(activeId = row.id)
    }

    fun forget(expectedActive: String?, row: SavedSessionProfile): SessionProfileCatalog {
        requireExact(expectedActive, row)
        return copy(rows = rows - row, activeId = activeId.takeUnless { it == row.id })
    }

    private fun requireExact(expectedActive: String?, row: SavedSessionProfile) {
        check(activeId == expectedActive && row in rows) { "The saved session profile changed. Review it again." }
    }

    fun encode(): ByteArray {
        val bytes = ByteArrayOutputStream()
        DataOutputStream(bytes).use { output ->
            output.writeInt(Magic)
            output.writeUTF(activeId.orEmpty())
            output.writeInt(rows.size)
            for (row in rows) {
                output.writeUTF(row.id)
                val document = row.document.encodeToByteArray()
                output.writeInt(document.size)
                output.write(document)
                val worker = row.worker
                output.writeBoolean(worker != null)
                if (worker != null) {
                    output.writeUTF(worker.fleet)
                    output.writeUTF(worker.originNode)
                    output.writeUTF(worker.originPin)
                    output.writeUTF(worker.originOnion)
                    output.writeLong(worker.originGeneration.toLong())
                    output.writeUTF(worker.node)
                    output.writeUTF(worker.pin)
                    output.writeUTF(worker.controlOnion)
                }
            }
        }
        return bytes.toByteArray().also { require(it.size <= MaxBytes) }
    }

    companion object {
        private const val Magic = 0x48535031 // HSP1
        private const val MaxProfiles = 16
        const val MaxBytes = 1024 * 1024

        fun decode(bytes: ByteArray): SessionProfileCatalog {
            require(bytes.size in 4..MaxBytes)
            val input = DataInputStream(ByteArrayInputStream(bytes))
            if (input.readInt() != Magic) {
                require(bytes.size <= MaxDocument)
                val document = bytes.decodeToString(throwOnInvalidSequence = true)
                require(document.trimStart().startsWith("{")) { "Invalid saved session profile format." }
                return SessionProfileCatalog(listOf(SavedSessionProfile("legacy", document)), "legacy")
            }
            try {
                val active = input.readUTF().ifEmpty { null }
                val count = input.readInt()
                require(count in 0..MaxProfiles)
                val rows = List(count) {
                    val id = input.readUTF()
                    val size = input.readInt()
                    require(size in 1..MaxDocument && size <= input.available())
                    val document = ByteArray(size).also(input::readFully).decodeToString(throwOnInvalidSequence = true)
                    val binding = if (input.readBoolean()) FleetWorkerBinding(
                        input.readUTF(), input.readUTF(), input.readUTF(), input.readUTF(), input.readLong().toULong(),
                        input.readUTF(), input.readUTF(), input.readUTF(),
                    ) else null
                    SavedSessionProfile(id, document, binding)
                }
                require(input.read() == -1)
                return SessionProfileCatalog(rows, active)
            } catch (error: IOException) {
                throw IllegalArgumentException("Invalid saved session profile catalog.", error)
            }
        }
    }
}

private const val MaxDocument = 128 * 1024
